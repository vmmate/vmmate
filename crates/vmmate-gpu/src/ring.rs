//! Transient upload memory for data the executor hands the GPU for one draw or dispatch
//! only: constant data past setBytes' 4 KiB limit (a constant buffer shorter than the
//! shader declares, padded with zeros; `Cb::Bytes`). Each used to be a fresh
//! `newBufferWithBytes:` (an IOKit round trip on the executor thread, ~45 us on M2, and
//! the matching free on Metal's completion thread): Direct2D effect chains drawn by
//! vmmate-d2dfx paid it on every draw. With the upload ring (default on;
//! `VMMATE_EXEC_UPLOAD_RING=0` turns it off) the same ring also takes realigned index ranges, mesh-stage constants and update staging
//! (design exec-upload-ring).
//!
//! Here the data is bump-allocated from shared-storage chunks. A full chunk is retired
//! with the serial being encoded (every command that read it was encoded at or before
//! then, and serials complete in order) and reused once that serial completed.

use std::collections::VecDeque;
use vmmate_metal::{Buffer, Device};

/// Bytes per chunk.
const CHUNK: usize = 1 << 20;
/// Offsets are aligned for any buffer binding (Metal's constant address space wants 256 on
/// some GPUs; 256 also keeps unrelated draws' data on separate cache lines).
pub(crate) const ALIGN: usize = 256;
/// Alignment of non-constant uploads (index ranges, blit staging): Metal's 4-byte index
/// offset rule and every texel or BC block size (at most 16 bytes).
pub(crate) const DATA_ALIGN: usize = 16;
/// Free chunks kept at most (more retired ones are released; 0 in `max_free`).
const MAX_FREE: usize = 8;
/// Free oversized buffers (`alloc` past a chunk) kept at most.
const MAX_BIG_FREE: usize = 4;
/// Upload-ring chunk (`Transient::upload_ring`).
pub(crate) const RING_CHUNK: usize = 4 << 20;
/// Collects between decay steps of the upload ring's high-water mark (about 2 s at Heaven's
/// 30k uploads/s): each step lowers it by 1/8 toward the chunks in flight and releases one
/// free oversized buffer, so memory a loading spike made is given back.
const TRIM_PERIOD: u32 = 1 << 16;

/// The upload ring: realigned index ranges, mesh-stage constants, the GS index table and update
/// staging come from the executor's upload ring (default on since DF3; `VMMATE_EXEC_UPLOAD_RING=0`
/// turns it off).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_EXEC_UPLOAD_RING").as_deref() != Ok("0"))
}

/// Zero-copy updates (with the upload ring): update payloads are blitted from the upload heap in
/// place, updates are not copied out of the heap first, and partial updates of big buffers are
/// blits instead of whole-buffer renames (design exec-upload-ring, "Zero-copy updates"; default on
/// since DF3; `VMMATE_EXEC_UPLOAD_ZC=0`, or the ring off, turns it off).
pub(crate) fn zc_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        enabled() && vmmate_brand::var("VMMATE_EXEC_UPLOAD_ZC").as_deref() != Ok("0")
    })
}

/// Upload-ring bytes in flight at most: 1/32 of the Mac's memory (256 MiB on an 8 GB M1),
/// 64-512 MiB.
pub(crate) fn budget() -> u64 {
    (vmmate_hostcaps::host().memory / 32).clamp(64 << 20, 512 << 20)
}

/// Memory a ring hands out: an MTLBuffer, or a CPU stand-in in tests.
pub(crate) trait Backing: Clone {
    type Dev;
    fn make(dev: &Self::Dev, len: usize) -> Result<Self, String>;
    fn len(&self) -> usize;
    fn write(&self, offset: usize, data: &[u8]) -> Result<(), String>;
    /// Copies `len` bytes from raw pointer `src` into `offset..offset + len` without forming a
    /// Rust slice reference over `src` (safe when `src` points into producer-owned shared memory
    /// where another thread may concurrently write a disjoint sub-range).
    ///
    /// # Safety
    /// `src..src + len` must be valid for reads and must not overlap `self`.
    unsafe fn write_raw(&self, offset: usize, src: *const u8, len: usize) -> Result<(), String>;
    fn write_zero(&self, offset: usize, len: usize) -> Result<(), String>;
}

impl Backing for Buffer {
    type Dev = Device;
    fn make(dev: &Device, len: usize) -> Result<Buffer, String> {
        dev.new_buffer(len)
    }
    fn len(&self) -> usize {
        Buffer::len(self)
    }
    fn write(&self, offset: usize, data: &[u8]) -> Result<(), String> {
        Buffer::write(self, offset, data)
    }
    unsafe fn write_raw(&self, offset: usize, src: *const u8, len: usize) -> Result<(), String> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| "buffer write overflow".to_string())?;
        if end > Buffer::len(self) {
            return Err(format!(
                "buffer write out of range ({offset}+{len} > {})",
                Buffer::len(self)
            ));
        }
        if len > 0 {
            // SAFETY: caller guarantees `src..src + len` is valid for reads and disjoint from
            // `self`; destination `offset..end` was just bounds-checked against `self.len()`.
            unsafe { std::ptr::copy_nonoverlapping(src, self.contents().add(offset), len) };
        }
        Ok(())
    }
    fn write_zero(&self, offset: usize, len: usize) -> Result<(), String> {
        Buffer::zero(self, offset, len)
    }
}

pub(crate) struct Transient<B: Backing = Buffer> {
    /// Bytes per chunk (0: [`CHUNK`]).
    chunk_bytes: usize,
    /// The chunk being filled and its next free offset.
    cur: Option<(B, usize)>,
    /// Full chunks with the serial that must complete before they are written again.
    retired: VecDeque<(u64, B)>,
    free: Vec<B>,
    /// Free chunks kept at most (0: [`MAX_FREE`]).
    max_free: usize,
    /// `alloc`s larger than a chunk: buffers of whole chunks, each retired with the serial
    /// it was handed out for and reused (smallest that fits) once that completed.
    big_retired: VecDeque<(u64, B)>,
    big_free: Vec<B>,
    /// Free oversized buffers kept at most (0: [`MAX_BIG_FREE`]).
    max_big_free: usize,
    /// Uploads past a chunk take a pooled oversized buffer (upload ring) instead of a
    /// buffer made with the data.
    pool_big: bool,
    /// Free oversized bytes kept at most (0: no limit beyond the count).
    max_big_free_bytes: usize,
    /// The highest encoding serial seen: chunks are never retired with a lower one.
    last_encoding: u64,
    /// Upload ring: free chunks are trimmed to a decaying high-water mark of chunks in
    /// flight (`peak`, lowered every [`TRIM_PERIOD`] collects, `ticks`).
    trim: bool,
    peak: usize,
    ticks: u32,
    /// Chunks made (stats; the steady state makes none).
    pub made: u64,
    /// Bytes handed out (stats).
    pub bytes: u64,
}

impl<B: Backing> Default for Transient<B> {
    fn default() -> Self {
        Transient {
            chunk_bytes: 0,
            cur: None,
            retired: VecDeque::new(),
            free: Vec::new(),
            max_free: 0,
            big_retired: VecDeque::new(),
            big_free: Vec::new(),
            max_big_free: 0,
            pool_big: false,
            max_big_free_bytes: 0,
            last_encoding: 0,
            trim: false,
            peak: 0,
            ticks: 0,
            made: 0,
            bytes: 0,
        }
    }
}

impl<B: Backing> Transient<B> {
    /// A ring of `chunk` byte chunks keeping up to `max_free` free ones (GPU-written
    /// scratch: tessellation, tess.rs).
    pub fn with_chunk(chunk: usize, max_free: usize) -> Self {
        Transient {
            chunk_bytes: chunk,
            max_free,
            ..Default::default()
        }
    }

    /// The executor's upload ring: `chunk` byte chunks, keeping every chunk the in-flight
    /// `budget` allows (so completions never release memory the next frame makes again)
    /// and pooling uploads past a chunk.
    pub fn upload_ring(chunk: usize, budget: u64) -> Self {
        let chunks = usize::try_from(budget / chunk.max(1) as u64).unwrap_or(usize::MAX);
        Transient {
            chunk_bytes: chunk,
            max_free: chunks.saturating_add(2),
            max_big_free: 16,
            pool_big: true,
            max_big_free_bytes: usize::try_from(budget / 2).unwrap_or(usize::MAX),
            trim: true,
            ..Default::default()
        }
    }

    /// Returns every chunk and oversized buffer whose serial completed to the free lists
    /// (past their limits they are released).
    pub fn collect(&mut self, completed: u64) {
        let max_free = if self.max_free == 0 {
            MAX_FREE
        } else {
            self.max_free
        };
        let max_big_free = if self.max_big_free == 0 {
            MAX_BIG_FREE
        } else {
            self.max_big_free
        };
        while self.retired.front().is_some_and(|(s, _)| *s <= completed) {
            if let Some((_, b)) = self.retired.pop_front()
                && self.free.len() < max_free
            {
                self.free.push(b);
            }
        }
        while self
            .big_retired
            .front()
            .is_some_and(|(s, _)| *s <= completed)
        {
            if let Some((_, b)) = self.big_retired.pop_front()
                && self.big_free.len() < max_big_free
                && (self.max_big_free_bytes == 0
                    || self.big_free.iter().map(|b| b.len()).sum::<usize>() + b.len()
                        <= self.max_big_free_bytes)
            {
                self.big_free.push(b);
            }
        }
        if self.trim {
            let live = self.retired.len() + usize::from(self.cur.is_some());
            self.peak = self.peak.max(live);
            self.ticks += 1;
            if self.ticks >= TRIM_PERIOD {
                self.ticks = 0;
                self.peak = live.max(self.peak - (self.peak / 8).max(1));
                self.big_free.pop();
            }
            self.free.truncate(self.peak.saturating_sub(live) + 2);
        }
    }

    /// Bytes the GPU may still be using: retired chunks and oversized buffers whose serial
    /// has not completed (as of the last `collect`) and the chunk being filled.
    pub fn in_flight_bytes(&self) -> u64 {
        let chunks = self.retired.len() + usize::from(self.cur.is_some());
        let big: usize = self.big_retired.iter().map(|(_, b)| b.len()).sum();
        (chunks * self.chunk() + big) as u64
    }

    /// The oldest serial memory in flight waits for (None: nothing retired).
    pub fn oldest_in_flight(&self) -> Option<u64> {
        let a = self.retired.front().map(|(s, _)| *s);
        let b = self.big_retired.front().map(|(s, _)| *s);
        a.into_iter().chain(b).min()
    }

    fn chunk(&self) -> usize {
        if self.chunk_bytes == 0 {
            CHUNK
        } else {
            self.chunk_bytes
        }
    }

    /// Copies `data` into transient memory the GPU may read until serial `encoding`
    /// completed; `completed` is the last completed serial. Returns the buffer and offset
    /// (256-aligned). Data larger than a chunk gets a buffer of its own.
    pub fn upload(
        &mut self,
        dev: &B::Dev,
        data: &[u8],
        encoding: u64,
        completed: u64,
    ) -> Result<(B, usize), String> {
        self.upload_aligned(dev, data, ALIGN, encoding, completed)
    }

    /// [`Transient::upload`] at an `align`-byte offset (a power of two).
    pub fn upload_aligned(
        &mut self,
        dev: &B::Dev,
        data: &[u8],
        align: usize,
        encoding: u64,
        completed: u64,
    ) -> Result<(B, usize), String> {
        if data.len() > self.chunk() && !self.pool_big {
            let b = B::make(dev, data.len())?;
            b.write(0, data)?;
            return Ok((b, 0));
        }
        let (b, off) = self.alloc_aligned(dev, data.len(), align, encoding, completed)?;
        b.write(off, data)?;
        Ok((b, off))
    }

    /// Copies `data` into transient memory zero-extended to `total_len` bytes (at a 256-byte
    /// aligned offset), avoiding an intermediate CPU staging buffer when padding short
    /// constant buffers past `setBytes`'s 4 KiB limit.
    #[cfg(test)]
    pub fn upload_padded(
        &mut self,
        dev: &B::Dev,
        data: &[u8],
        total_len: usize,
        encoding: u64,
        completed: u64,
    ) -> Result<(B, usize), String> {
        // SAFETY: `data` is a valid Rust slice, disjoint from any buffer this ring allocates.
        unsafe {
            self.upload_padded_raw(
                dev,
                data.as_ptr(),
                data.len(),
                total_len,
                encoding,
                completed,
            )
        }
    }

    /// Raw-pointer variant of [`Transient::upload_padded`]: copies `data_len` bytes from `src`
    /// without forming a `&[u8]` over producer-owned memory, then zero-fills up to `total_len`.
    ///
    /// # Safety
    /// `src..src + data_len` must be valid for reads and disjoint from this ring's buffers.
    pub unsafe fn upload_padded_raw(
        &mut self,
        dev: &B::Dev,
        src: *const u8,
        data_len: usize,
        total_len: usize,
        encoding: u64,
        completed: u64,
    ) -> Result<(B, usize), String> {
        let total = total_len.max(data_len);
        if total > self.chunk() && !self.pool_big {
            let b = B::make(dev, total)?;
            // SAFETY: forwarded caller contract.
            unsafe { b.write_raw(0, src, data_len)? };
            if total > data_len {
                b.write_zero(data_len, total - data_len)?;
            }
            return Ok((b, 0));
        }
        let (b, off) = self.alloc_aligned(dev, total, ALIGN, encoding, completed)?;
        // SAFETY: forwarded caller contract.
        unsafe { b.write_raw(off, src, data_len)? };
        if total > data_len {
            b.write_zero(off + data_len, total - data_len)?;
        }
        Ok((b, off))
    }

    /// `len` bytes (256-aligned offset) the GPU may use until serial `encoding` completed,
    /// contents undefined; `completed` is the last completed serial. More than a chunk gets
    /// a buffer of its own (whole chunks, pooled: reused once `encoding` completed).
    pub fn alloc(
        &mut self,
        dev: &B::Dev,
        len: usize,
        encoding: u64,
        completed: u64,
    ) -> Result<(B, usize), String> {
        self.alloc_aligned(dev, len, ALIGN, encoding, completed)
    }

    /// [`Transient::alloc`] at an `align`-byte offset (a power of two, at most a chunk).
    pub fn alloc_aligned(
        &mut self,
        dev: &B::Dev,
        len: usize,
        align: usize,
        encoding: u64,
        completed: u64,
    ) -> Result<(B, usize), String> {
        let chunk = self.chunk();
        if !align.is_power_of_two() || align > chunk {
            return Err(format!("transient ring: alignment {align}"));
        }
        self.collect(completed);
        self.bytes += len as u64;
        // (serials only grow; a stale lower one must not retire a chunk early)
        let encoding = encoding.max(self.last_encoding);
        self.last_encoding = encoding;
        if len > chunk {
            // whole chunks, so draws of similar sizes share pooled buffers
            let size = len.div_ceil(chunk).saturating_mul(chunk);
            let best = (self.big_free.iter().enumerate())
                .filter(|(_, b)| b.len() >= size)
                .min_by_key(|(_, b)| b.len())
                .map(|(i, _)| i);
            let b = match best {
                Some(i) => self.big_free.swap_remove(i),
                None => {
                    self.made += 1;
                    B::make(dev, size)?
                }
            };
            self.big_retired.push_back((encoding, b.clone()));
            return Ok((b, 0));
        }
        let fits = self
            .cur
            .as_ref()
            .is_some_and(|(_, used)| used.next_multiple_of(align) + len <= chunk);
        if !fits {
            if let Some((b, _)) = self.cur.take() {
                self.retired.push_back((encoding, b));
            }
            let b = match self.free.pop() {
                Some(b) => b,
                None => {
                    self.made += 1;
                    B::make(dev, chunk)?
                }
            };
            self.cur = Some((b, 0));
        }
        let Some((b, used)) = self.cur.as_mut() else {
            return Err("transient ring: no chunk".into());
        };
        let off = used.next_multiple_of(align);
        *used = off + len;
        Ok((b.clone(), off))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// CPU memory standing in for an MTLBuffer (identity: the allocation).
    #[derive(Clone)]
    struct Mem(Rc<RefCell<Vec<u8>>>);

    impl Mem {
        fn id(&self) -> usize {
            Rc::as_ptr(&self.0) as usize
        }
        fn get(&self, off: usize, n: usize) -> Vec<u8> {
            self.0.borrow()[off..off + n].to_vec()
        }
    }

    impl Backing for Mem {
        type Dev = ();
        fn make(_: &(), len: usize) -> Result<Mem, String> {
            Ok(Mem(Rc::new(RefCell::new(vec![0; len]))))
        }
        fn len(&self) -> usize {
            self.0.borrow().len()
        }
        fn write(&self, off: usize, data: &[u8]) -> Result<(), String> {
            let mut m = self.0.borrow_mut();
            let end = off.checked_add(data.len()).ok_or("overflow")?;
            m.get_mut(off..end)
                .ok_or("out of range")?
                .copy_from_slice(data);
            Ok(())
        }
        unsafe fn write_raw(&self, off: usize, src: *const u8, len: usize) -> Result<(), String> {
            let mut m = self.0.borrow_mut();
            let end = off.checked_add(len).ok_or("overflow")?;
            let dst = m.get_mut(off..end).ok_or("out of range")?;
            if len > 0 {
                // SAFETY: caller guarantees `src..src + len` is valid and disjoint.
                unsafe { std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), len) };
            }
            Ok(())
        }
        fn write_zero(&self, off: usize, len: usize) -> Result<(), String> {
            let mut m = self.0.borrow_mut();
            let end = off.checked_add(len).ok_or("overflow")?;
            m.get_mut(off..end).ok_or("out of range")?.fill(0);
            Ok(())
        }
    }

    /// Deterministic xorshift.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn upload_padded_writes_data_and_zeros_tail() {
        let mut t = Transient::<Mem>::upload_ring(1024, 1 << 20);
        // Pre-dirty the chunk so zeroing is actually verified after reuse.
        let (a, _) = t.upload(&(), &[0xAA; 600], 1, 0).unwrap();
        let (b, _) = t.upload(&(), &[0xBB; 600], 2, 0).unwrap();
        assert_ne!(a.id(), b.id());
        // Serial 2 (the serial being encoded when `a` overflowed) completed: next wrap reuses `a`.
        let (c, off) = t.upload_padded(&(), &[1, 2, 3, 4], 512, 3, 2).unwrap();
        assert_eq!(c.id(), a.id(), "reused dirty chunk");
        assert_eq!(off, 0);
        let got = c.get(0, 512);
        assert_eq!(&got[..4], &[1, 2, 3, 4]);
        assert!(got[4..].iter().all(|&x| x == 0), "tail must be zeroed");
    }

    #[test]
    fn alignment_is_per_allocation() {
        let mut t = Transient::<Mem>::upload_ring(4096, 1 << 20);
        let (_, a) = t.alloc_aligned(&(), 3, DATA_ALIGN, 1, 0).unwrap();
        let (_, b) = t.alloc_aligned(&(), 5, DATA_ALIGN, 1, 0).unwrap();
        let (_, c) = t.alloc_aligned(&(), 7, ALIGN, 1, 0).unwrap();
        let (_, d) = t.alloc_aligned(&(), 1, DATA_ALIGN, 1, 0).unwrap();
        assert_eq!((a, b, c, d), (0, 16, 256, 272));
        assert!(
            t.alloc_aligned(&(), 1, 24, 1, 0).is_err(),
            "not a power of two"
        );
        assert!(t.alloc_aligned(&(), 1, 8192, 1, 0).is_err(), "past a chunk");
        assert_eq!(t.bytes, 16);
    }

    #[test]
    fn the_ring_wraps_and_reuses_a_chunk_only_after_its_serial() {
        let mut t = Transient::<Mem>::upload_ring(1024, 1 << 20);
        let (a, _) = t.upload_aligned(&(), &[1; 600], DATA_ALIGN, 1, 0).unwrap();
        // does not fit: the first chunk is retired with serial 2 (the one being encoded)
        let (b, off) = t.upload_aligned(&(), &[2; 600], DATA_ALIGN, 2, 0).unwrap();
        assert_ne!(a.id(), b.id());
        assert_eq!(off, 0);
        assert_eq!(t.oldest_in_flight(), Some(2));
        // serial 1 completed, not 2: the next wrap still makes a chunk
        let (c, _) = t.upload_aligned(&(), &[3; 600], DATA_ALIGN, 3, 1).unwrap();
        assert!(c.id() != a.id() && c.id() != b.id());
        assert_eq!(t.made, 3);
        assert_eq!(a.get(0, 600), vec![1; 600], "in-flight bytes untouched");
        // serial 2 completed: the next wrap reuses the first chunk
        let (d, _) = t.upload_aligned(&(), &[4; 600], DATA_ALIGN, 4, 2).unwrap();
        assert_eq!(d.id(), a.id(), "recycled");
        assert_eq!(t.made, 3);
        assert_eq!(d.get(0, 600), vec![4; 600]);
    }

    /// A caller passing a stale (lower) encoding serial cannot retire a chunk before the
    /// serial an earlier allocation in it was handed out for.
    #[test]
    fn a_stale_serial_never_retires_a_chunk_early() {
        let mut t = Transient::<Mem>::upload_ring(1024, 1 << 20);
        let (a, _) = t.upload_aligned(&(), &[1; 600], DATA_ALIGN, 5, 0).unwrap();
        // overflows with serial 3: the chunk read by serial 5 is retired with 5
        t.upload_aligned(&(), &[2; 600], DATA_ALIGN, 3, 0).unwrap();
        assert_eq!(t.oldest_in_flight(), Some(5));
        t.collect(4);
        let (b, _) = t.upload_aligned(&(), &[3; 600], DATA_ALIGN, 6, 4).unwrap();
        assert_ne!(b.id(), a.id(), "serial 5 has not completed");
        assert_eq!(a.get(0, 600), vec![1; 600]);
    }

    #[test]
    fn uploads_past_a_chunk_are_pooled_in_ring_mode() {
        let mut t = Transient::<Mem>::upload_ring(1024, 1 << 20);
        let (a, off) = t.upload_aligned(&(), &[9; 3000], DATA_ALIGN, 1, 0).unwrap();
        assert_eq!((a.len(), off), (3072, 0), "whole chunks");
        assert_eq!(t.in_flight_bytes(), 3072);
        t.collect(1);
        let (b, _) = t.upload_aligned(&(), &[8; 2500], DATA_ALIGN, 2, 1).unwrap();
        assert_eq!(b.id(), a.id(), "pooled");
        assert_eq!(t.made, 1);
        // the default (constant) ring keeps making a buffer with the data
        let mut d = Transient::<Mem>::default();
        let (x, _) = d.upload(&(), &vec![1; CHUNK + 1], 1, 0).unwrap();
        assert_eq!(x.len(), CHUNK + 1);
        assert_eq!(d.made, 0, "not a ring chunk");
    }

    #[test]
    fn the_free_list_keeps_what_the_budget_lets_be_in_flight() {
        // budget 8 chunks: a frame of 6 chunks in flight comes back whole, so the next
        // frames make none
        let mut t = Transient::<Mem>::upload_ring(1024, 8 * 1024);
        for serial in 1..=5 {
            for _ in 0..6 {
                t.alloc_aligned(&(), 1024, DATA_ALIGN, serial, serial - 1)
                    .unwrap();
            }
        }
        // every frame's serial completes one frame later
        assert!(t.made <= 7, "made {} chunks", t.made);
        t.collect(u64::MAX);
        assert!(t.free.len() <= 10);
        // a plain ring keeps at most MAX_FREE
        let mut p = Transient::<Mem>::with_chunk(1024, 0);
        for i in 0..20 {
            p.alloc(&(), 1024, i + 1, 0).unwrap();
        }
        p.collect(u64::MAX);
        assert_eq!(p.free.len(), MAX_FREE);
    }

    /// A spike's chunks are given back once the ring has been quiet for a while (the
    /// high-water mark decays), and a steady state keeps what it needs.
    #[test]
    fn the_upload_ring_trims_after_a_spike() {
        let mut t = Transient::<Mem>::upload_ring(1024, 1 << 20);
        for _ in 0..40 {
            t.alloc_aligned(&(), 1024, DATA_ALIGN, 1, 0).unwrap();
        }
        let (_, big) = (0, t.alloc_aligned(&(), 4096, DATA_ALIGN, 1, 0).unwrap());
        drop(big);
        t.collect(1);
        assert!(t.free.len() >= 38, "the spike's chunks are kept at first");
        assert_eq!(t.big_free.len(), 1);
        // steady: one chunk a serial, each completing at once
        let made = t.made;
        for s in 2..20 * TRIM_PERIOD as u64 {
            t.alloc_aligned(&(), 1024, DATA_ALIGN, s, s - 1).unwrap();
        }
        assert!(t.free.len() <= 4, "trimmed to {} free chunks", t.free.len());
        assert!(t.big_free.is_empty(), "oversized buffers given back");
        assert_eq!(t.made, made, "the steady state made none");
    }

    /// Mixed sizes and alignments, completion advancing at random: every allocation still
    /// in flight (its serial not completed) keeps its bytes, chunks come back only after
    /// completion, and once the GPU keeps up no chunk is made.
    #[test]
    fn stress_mixed_sizes_never_overwrites_in_flight_data() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let chunk = 64 << 10;
        let mut t = Transient::<Mem>::upload_ring(chunk, 64 * chunk as u64);
        // (serial, buffer, offset, pattern byte, len)
        let mut live: VecDeque<(u64, Mem, usize, u8, usize)> = VecDeque::new();
        let (mut encoding, mut completed) = (1u64, 0u64);
        let mut made_at_half = 0;
        for i in 0..20_000u32 {
            let len = match rng.below(10) {
                0 => rng.below(chunk as u64 * 3) as usize + 1, // past a chunk
                1..=3 => rng.below(4096) as usize + 4096,      // big constants
                _ => rng.below(512) as usize + 1,              // small
            };
            let align = if rng.below(2) == 0 { ALIGN } else { DATA_ALIGN };
            let pat = (i % 251) as u8 + 1;
            let data = vec![pat; len];
            let (b, off) = t
                .upload_aligned(&(), &data, align, encoding, completed)
                .unwrap();
            assert_eq!(off % align, 0);
            assert!(off + len <= b.len());
            live.push_back((encoding, b, off, pat, len));
            // the encoder commits now and then; the GPU completes in order, lagging
            if rng.below(8) == 0 {
                encoding += 1;
            }
            // first half: the GPU lags up to 6 serials; second half: it keeps up
            let lag = if i < 10_000 { rng.below(7) } else { 1 };
            completed = completed.max(encoding.saturating_sub(lag + 1));
            while live.front().is_some_and(|(s, ..)| *s <= completed) {
                live.pop_front();
            }
            for (s, b, off, pat, len) in &live {
                assert!(*s > completed);
                let got = b.get(*off, *len);
                assert!(got.iter().all(|x| x == pat), "in-flight data overwritten");
            }
            if i == 15_000 {
                made_at_half = t.made;
            }
        }
        assert!(
            t.in_flight_bytes() <= 32 * chunk as u64,
            "{} bytes in flight",
            t.in_flight_bytes()
        );
        assert_eq!(t.made, made_at_half, "steady state makes no chunk");
    }

    #[test]
    fn chunks_are_reused_only_after_their_serial() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let mut t = Transient::<Buffer>::default();
        let big = vec![7u8; 5000];
        let (a, off) = t.upload(&dev, &big, 1, 0).unwrap();
        assert_eq!(off, 0);
        let (a2, off2) = t.upload(&dev, &big, 1, 0).unwrap();
        assert_eq!(a.contents(), a2.contents(), "same chunk");
        assert_eq!(off2, 5120, "aligned to 256");
        let mut out = vec![0u8; 5000];
        a2.read(off2, &mut out).unwrap();
        assert_eq!(out, big);
        // fill the chunk: the next one is fresh while serial 2 has not completed
        let n = CHUNK / 5120;
        for _ in 0..n {
            t.upload(&dev, &big, 2, 1).unwrap();
        }
        assert_eq!(t.made, 2);
        let first = a.contents();
        // serial 2 completed: once the second chunk is full the first comes back
        for _ in 0..n + 1 {
            t.upload(&dev, &big, 3, 2).unwrap();
        }
        let (c, _) = t.upload(&dev, &big, 3, 2).unwrap();
        assert_eq!(t.made, 2, "no third chunk");
        assert_eq!(c.contents(), first, "the first chunk recycled");
        // larger than a chunk: a buffer of its own
        let (d, off) = t.upload(&dev, &vec![1u8; CHUNK + 1], 3, 2).unwrap();
        assert_eq!((d.len(), off), (CHUNK + 1, 0));
    }

    #[test]
    fn oversized_allocs_are_pooled_and_counted_in_flight() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let mut t = Transient::<Buffer>::with_chunk(4096, 2);
        // 2.5 chunks: three whole chunks, in flight until serial 1 completed
        let (a, _) = t.alloc(&dev, 10_000, 1, 0).unwrap();
        assert_eq!(a.len(), 3 * 4096);
        assert_eq!(t.in_flight_bytes(), 3 * 4096);
        assert_eq!(t.oldest_in_flight(), Some(1));
        // not completed: a second buffer
        let (b, _) = t.alloc(&dev, 9000, 2, 0).unwrap();
        assert_ne!(a.contents(), b.contents());
        assert_eq!(t.made, 2);
        // serial 1 completed: the first comes back for a draw it fits
        let (c, _) = t.alloc(&dev, 12_000, 3, 1).unwrap();
        assert_eq!(c.contents(), a.contents(), "pooled");
        assert_eq!(t.made, 2);
        // small allocations: chunks, with the free list capped at 2
        for i in 0..8 {
            t.alloc(&dev, 4096, 4 + i, 3).unwrap();
        }
        t.collect(100);
        assert_eq!(t.free.len(), 2, "free list capped");
        assert_eq!(t.oldest_in_flight(), None);
        assert_eq!(t.in_flight_bytes(), 4096, "only the chunk being filled");
    }
}
