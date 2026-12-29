//! Guest memory access. Every guest read and write of the provider goes through a [Guest]: in the
//! engine that is xtajit's fault-safe copy_in/copy_out ([Host], contract item 7, H1); in tests an
//! [Arena] of fake guest memory with unmapped and read-only ranges. W3a extends this.

use vmmate_d3d_w64abi::NdllHost;

/// A guest access that faulted (or left the 32-bit space): the first guest address that did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub addr: u32,
    pub write: bool,
}

/// Fault-safe access to 32-bit guest memory. Nothing is unwound on a fault: the call returns Err.
pub trait Guest {
    fn read(&self, src: u32, dst: &mut [u8]) -> Result<(), Fault>;
    fn write(&self, dst: u32, src: &[u8]) -> Result<(), Fault>;

    fn read_u32(&self, src: u32) -> Result<u32, Fault> {
        let mut b = [0u8; 4];
        self.read(src, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn write_u32(&self, dst: u32, v: u32) -> Result<(), Fault> {
        self.write(dst, &v.to_le_bytes())
    }

    /// The host address of guest address addr, for the slab words the provider accesses
    /// atomically in place (count and lock words). The engine's guest memory is host memory.
    fn host(&self, addr: u32) -> u64 {
        u64::from(addr)
    }

    /// A NUL-terminated guest string of at most max bytes (SemanticName, debug names). None when
    /// no NUL comes within max.
    fn read_cstr(&self, src: u32, max: usize) -> Result<Option<Vec<u8>>, Fault> {
        let mut out = Vec::new();
        let mut at = src;
        while out.len() < max {
            let n = (64 - (at as usize % 64)).min(max - out.len());
            let mut b = [0u8; 64];
            self.read(at, &mut b[..n])?;
            if let Some(z) = b[..n].iter().position(|&c| c == 0) {
                out.extend_from_slice(&b[..z]);
                return Ok(Some(out));
            }
            out.extend_from_slice(&b[..n]);
            at = at.wrapping_add(n as u32);
        }
        Ok(None)
    }

    /// N little-endian u32s at src.
    fn read_words<const N: usize>(&self, src: u32) -> Result<[u32; N], Fault> {
        let mut b = [0u8; 64];
        let n = 4 * N;
        assert!(n <= b.len(), "read_words reads at most 16 words");
        self.read(src, &mut b[..n])?;
        let mut out = [0u32; N];
        for (i, w) in out.iter_mut().enumerate() {
            *w = u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
        }
        Ok(out)
    }
}

/// The engine's guest: NdllHost's copy routines. Guest addresses are host addresses below 4 GiB.
pub struct Host(pub NdllHost);

/// Windows page size (guest pages are probed at this granularity to name the faulting address).
const PAGE: u32 = 4096;

/// The first page-granular address in [at, at + len) that probe cannot access (at when every page
/// probes fine, e.g. a racing VirtualProtect undid the fault).
fn first_bad(at: u32, len: usize, write: bool, probe: impl Fn(u32) -> bool) -> Fault {
    let end = u64::from(at) + len as u64;
    let mut a = u64::from(at);
    while a < end {
        if a > u64::from(u32::MAX) || !probe(a as u32) {
            return Fault {
                addr: a.min(u64::from(u32::MAX)) as u32,
                write,
            };
        }
        a = (a | u64::from(PAGE - 1)) + 1;
    }
    Fault { addr: at, write }
}

/// Stats on only: copy_in and copy_out calls and bytes, for the offthread line's
/// per-op guest-copy count.
pub static COPIES: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

fn count_copy(kind: usize, len: usize) {
    if crate::ctx::cs::stats_on() {
        COPIES[kind].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        COPIES[kind + 1].fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Guest for Host {
    fn read(&self, src: u32, dst: &mut [u8]) -> Result<(), Fault> {
        count_copy(0, dst.len());
        // SAFETY: copy_in writes at most dst.len() bytes into dst and reads guest memory fault-safely.
        if unsafe { (self.0.copy_in)(dst.as_mut_ptr(), u64::from(src), dst.len()) } == 0 {
            return Ok(());
        }
        Err(first_bad(src, dst.len(), false, |a| {
            let mut b = 0u8;
            // SAFETY: one byte into a local, read fault-safely.
            unsafe { (self.0.copy_in)(&mut b, u64::from(a), 1) == 0 }
        }))
    }

    fn write(&self, dst: u32, src: &[u8]) -> Result<(), Fault> {
        count_copy(2, src.len());
        // SAFETY: copy_out reads src.len() bytes of src and writes guest memory fault-safely.
        if unsafe { (self.0.copy_out)(u64::from(dst), src.as_ptr(), src.len()) } == 0 {
            return Ok(());
        }
        // Name the first unwritable page by probing reads only: a write probe could race the app.
        // A readable page that refused the write is named by the range start instead.
        let f = first_bad(dst, src.len(), true, |a| {
            let mut b = 0u8;
            // SAFETY: one byte into a local, read fault-safely.
            unsafe { (self.0.copy_in)(&mut b, u64::from(a), 1) == 0 }
        });
        Err(f)
    }
}

/// Fake guest memory for tests: len bytes at guest address base, with ranges that fault on read
/// and write ([Arena::unmap]) or on write only ([Arena::protect]).
/// [Arena]'s fault count (atomic, so an Arena can serve several test threads).
#[derive(Default, Debug)]
pub struct FaultCount(std::sync::atomic::AtomicU32);

impl FaultCount {
    pub fn get(&self) -> u32 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn set(&self, v: u32) {
        self.0.store(v, std::sync::atomic::Ordering::Relaxed)
    }
}

pub struct Arena {
    pub base: u32,
    /// Words, so slab count and lock words in the arena can be used atomically ([Guest::host]).
    mem: Box<[std::sync::atomic::AtomicU32]>,
    unmapped: std::sync::RwLock<Vec<(u32, u32)>>,
    readonly: std::sync::RwLock<Vec<(u32, u32)>>,
    /// Faults seen so far (tests assert on them).
    pub faults: FaultCount,
}

impl Arena {
    pub fn new(base: u32, len: usize) -> Arena {
        Arena {
            base,
            mem: (0..len.div_ceil(4))
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            unmapped: Default::default(),
            readonly: Default::default(),
            faults: Default::default(),
        }
    }

    pub fn unmap(&self, at: u32, len: u32) {
        self.unmapped
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push((at, len));
    }

    pub fn protect(&self, at: u32, len: u32) {
        self.readonly
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push((at, len));
    }

    fn hit(list: &[(u32, u32)], at: u32, len: usize) -> Option<u32> {
        let end = u64::from(at) + len as u64;
        list.iter()
            .filter(|&&(a, l)| u64::from(a) < end && u64::from(at) < u64::from(a) + u64::from(l))
            .map(|&(a, _)| a.max(at))
            .min()
    }

    fn range(&self, at: u32, len: usize, write: bool) -> Result<std::ops::Range<usize>, Fault> {
        let fault = |addr| {
            self.faults.set(self.faults.get() + 1);
            Err(Fault { addr, write })
        };
        if at < self.base {
            return fault(at);
        }
        let off = (at - self.base) as usize;
        let n = self.mem.len() * 4;
        if off.checked_add(len).is_none_or(|e| e > n) {
            return fault(at.max(self.base.wrapping_add(n as u32)));
        }
        if let Some(a) = Self::hit(
            &self.unmapped.read().unwrap_or_else(|e| e.into_inner()),
            at,
            len,
        ) {
            return fault(a);
        }
        if write
            && let Some(a) = Self::hit(
                &self.readonly.read().unwrap_or_else(|e| e.into_inner()),
                at,
                len,
            )
        {
            return fault(a);
        }
        Ok(off..off + len)
    }

    fn get(&self, i: usize) -> u8 {
        (self.mem[i / 4].load(std::sync::atomic::Ordering::Relaxed) >> (8 * (i % 4))) as u8
    }

    fn set(&self, i: usize, v: u8) {
        let sh = 8 * (i % 4);
        let w = &self.mem[i / 4];
        let old = w.load(std::sync::atomic::Ordering::Relaxed);
        w.store(
            (old & !(0xff << sh)) | u32::from(v) << sh,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Direct access for test setup (no fault checks).
    pub fn poke(&self, at: u32, bytes: &[u8]) {
        let off = (at - self.base) as usize;
        for (i, &b) in bytes.iter().enumerate() {
            self.set(off + i, b);
        }
    }

    pub fn peek(&self, at: u32, len: usize) -> Vec<u8> {
        let off = (at - self.base) as usize;
        (off..off + len).map(|i| self.get(i)).collect()
    }

    pub fn peek_u32(&self, at: u32) -> u32 {
        let b = self.peek(at, 4);
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }
}

impl Guest for Arena {
    fn read(&self, src: u32, dst: &mut [u8]) -> Result<(), Fault> {
        let r = self.range(src, dst.len(), false)?;
        for (d, i) in dst.iter_mut().zip(r) {
            *d = self.get(i);
        }
        Ok(())
    }

    fn write(&self, dst: u32, src: &[u8]) -> Result<(), Fault> {
        let r = self.range(dst, src.len(), true)?;
        for (&s, i) in src.iter().zip(r) {
            self.set(i, s);
        }
        Ok(())
    }

    fn host(&self, addr: u32) -> u64 {
        assert!(
            addr >= self.base && addr.is_multiple_of(4),
            "not an arena word"
        );
        let w = ((addr - self.base) / 4) as usize;
        &self.mem[w] as *const std::sync::atomic::AtomicU32 as usize as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_faults_name_the_first_bad_address() {
        let a = Arena::new(0x1000, 0x3000);
        a.unmap(0x2000, 0x1000);
        a.protect(0x3000, 0x100);
        assert!(a.write_u32(0x1ffc, 7).is_ok());
        assert_eq!(a.read_u32(0x1ffc), Ok(7));
        let mut b = [0u8; 8];
        assert_eq!(
            a.read(0x1ffc, &mut b),
            Err(Fault {
                addr: 0x2000,
                write: false
            })
        );
        assert_eq!(a.read_u32(0x3000), Ok(0));
        assert_eq!(a.write_u32(0x3004, 1).unwrap_err().addr, 0x3004);
        assert_eq!(a.read_u32(0x0ffc).unwrap_err().addr, 0x0ffc);
        assert!(a.read_u32(0x3ffe).is_err(), "past the end");
        assert_eq!(a.faults.get(), 4);
        assert_eq!(a.read_words::<2>(0x1ff8), Ok([0, 7]));
        a.poke(0x1100, b"POSITION ");
        assert_eq!(a.read_cstr(0x1100, 64), Ok(Some(b"POSITION".to_vec())));
        assert_eq!(a.read_cstr(0x1100, 4), Ok(None), "no NUL within max");
        let b = Arena::new(0x1000, 0x2000);
        b.unmap(0x2000, 0x1000);
        b.poke(0x1ffa, b"abcdef");
        assert_eq!(b.read_cstr(0x1ffa, 64).unwrap_err().addr, 0x2000);
        // SAFETY: host() names a live, aligned word of the arena.
        let w = unsafe { &*(a.host(0x1ffc) as usize as *const std::sync::atomic::AtomicU32) };
        w.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(a.peek_u32(0x1ffc), 8);
    }

    #[test]
    fn first_bad_walks_pages() {
        let f = first_bad(0x0ff0, 0x3000, false, |a| a < 0x2000);
        assert_eq!(f.addr, 0x2000);
        assert_eq!(first_bad(0x10, 8, true, |_| true).addr, 0x10);
        assert_eq!(first_bad(u32::MAX - 1, 8, false, |_| true).addr, u32::MAX);
    }
}
