//! mfbufstress.exe: hammers mfplat's large memory buffers (engine patch 0130
//! mfplat-large-buffer-cache: freed blocks of 1 MB or more are cached for reuse) from
//! several threads. Every thread keeps up to two buffers alive with its own byte pattern written
//! through them and checks the pattern before releasing: a block handed out twice, or reused
//! while alive, breaks a pattern. Afterwards, idle for 3 s, the cache must have returned
//! everything (private bytes back near the start). Test tool only, never shipped.
//!
//! Output: `mfbufstress ok threads=N buffers=N private_mb_start=S peak=P idle=I` or
//! `mfbufstress FAIL ...` (exit 1).

#[cfg(not(windows))]
fn main() {
    eprintln!("mfbufstress is a Windows program (--target x86_64-pc-windows-gnu)");
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::run());
}

#[cfg(windows)]
mod win {
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::Win32::Media::MediaFoundation::*;

    #[repr(C)]
    #[derive(Default)]
    struct Mbi {
        base: usize,
        alloc_base: usize,
        alloc_protect: u32,
        partition: u16,
        region_size: usize,
        state: u32,
        protect: u32,
        kind: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualQuery(addr: usize, mbi: *mut Mbi, len: usize) -> usize;
    }

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_PRIVATE: u32 = 0x20000;

    /// Committed private memory of this process, in MB (a walk of the address space: the
    /// counters of GetProcessMemoryInfo are not kept by Wine).
    fn private_mb() -> usize {
        let (mut addr, mut total) = (0x10000usize, 0usize);
        let mut m = Mbi::default();
        // SAFETY: VirtualQuery fills a correctly sized structure.
        while (addr as u64) < 0x7fff_ffff_0000
            && unsafe { VirtualQuery(addr, &mut m, std::mem::size_of::<Mbi>()) } != 0
        {
            if m.state == MEM_COMMIT && m.kind == MEM_PRIVATE {
                total += m.region_size;
            }
            if m.region_size == 0 {
                break;
            }
            addr = m.base + m.region_size;
        }
        total >> 20
    }

    /// Committed private regions of a test buffer's size (page-rounded): buffers alive or kept in
    /// mfplat's cache.
    fn cached_blocks() -> usize {
        by_size().iter().sum()
    }

    fn by_size() -> [usize; 3] {
        let (mut addr, mut n) = (0x10000usize, [0usize; 3]);
        let mut m = Mbi::default();
        // SAFETY: as private_mb.
        while (addr as u64) < 0x7fff_ffff_0000
            && unsafe { VirtualQuery(addr, &mut m, std::mem::size_of::<Mbi>()) } != 0
        {
            if m.state == MEM_COMMIT
                && m.kind == MEM_PRIVATE
                && m.base == m.alloc_base
                && let Some(i) = SIZES
                    .iter()
                    .position(|&z| (z as usize..z as usize + 0x10000).contains(&m.region_size))
            {
                n[i] += 1;
            }
            if m.region_size == 0 {
                break;
            }
            addr = m.base + m.region_size;
        }
        n
    }

    // odd sizes (64K-rounded 1.06 MB, 4.06 MB, a 4K NV12 frame), so no other region of the
    // process has one
    const SIZES: [u32; 3] = [0x103000, 0x405000, 3840 * 2160 * 2];
    const THREADS: u64 = 6;
    const ROUNDS: u64 = 300;

    struct Live {
        buf: IMFMediaBuffer,
        len: usize,
        tag: u64,
    }

    /// Writes `tag` at a few offsets through the buffer.
    /// Offsets of the tag: start, a third, a half, the last aligned word.
    fn offsets(len: usize) -> [usize; 4] {
        [0, (len / 3) & !7, (len / 2) & !7, (len - 8) & !7]
    }

    unsafe fn stamp(b: &IMFMediaBuffer, len: usize, tag: u64) -> bool {
        let mut p = std::ptr::null_mut();
        let mut max = 0u32;
        // SAFETY: COM calls; writes within the locked length.
        unsafe {
            if b.Lock(&mut p, Some(&mut max), None).is_err() || p.is_null() || (max as usize) < len
            {
                return false;
            }
            for off in offsets(len) {
                (p.add(off) as *mut u64).write_unaligned(tag);
            }
            let _ = b.Unlock();
        }
        true
    }

    unsafe fn intact(l: &Live) -> bool {
        let mut p = std::ptr::null_mut();
        // SAFETY: COM calls; reads within the locked length.
        unsafe {
            if l.buf.Lock(&mut p, None, None).is_err() || p.is_null() {
                return false;
            }
            let ok = offsets(l.len)
                .iter()
                .all(|&off| (p.add(off) as *const u64).read_unaligned() == l.tag);
            let _ = l.buf.Unlock();
            ok
        }
    }

    pub fn run() -> i32 {
        // SAFETY: plain MF startup.
        if unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.is_err() {
            println!("mfbufstress FAIL MFStartup");
            return 1;
        }
        let start = private_mb();
        let blocks_start = cached_blocks();
        let made = AtomicU64::new(0);
        let peak = std::sync::atomic::AtomicUsize::new(0);
        let bad = AtomicU64::new(0);
        std::thread::scope(|sc| {
            for t in 0..THREADS {
                let (made, bad, peak) = (&made, &bad, &peak);
                sc.spawn(move || {
                    let mut live: Vec<Live> = vec![];
                    let mut seed = 0x9e37_79b9u64 ^ t;
                    for r in 0..ROUNDS {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        let size = SIZES[(seed % 3) as usize];
                        // SAFETY: plain MF call.
                        let Ok(buf) = (unsafe { MFCreateMemoryBuffer(size) }) else {
                            bad.fetch_add(1, Ordering::Relaxed);
                            continue;
                        };
                        // unique per buffer: thread and round
                        let tag = (t << 32) | r | 0x5a5a_0000_0000_0000;
                        // SAFETY: a live buffer of `size` bytes.
                        if !unsafe { stamp(&buf, size as usize, tag) } {
                            bad.fetch_add(1, Ordering::Relaxed);
                        }
                        made.fetch_add(1, Ordering::Relaxed);
                        live.push(Live {
                            buf,
                            len: size as usize,
                            tag,
                        });
                        if r % 50 == 0 {
                            peak.fetch_max(private_mb(), Ordering::Relaxed);
                        }
                        if live.len() > 2 {
                            let l = live.remove((seed % 3) as usize);
                            // SAFETY: the buffer is alive.
                            if !unsafe { intact(&l) } {
                                bad.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    for l in live.drain(..) {
                        // SAFETY: the buffer is alive.
                        if !unsafe { intact(&l) } {
                            bad.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        let after = private_mb();
        let blocks_after = cached_blocks();
        let cached_mb_after: usize = by_size()
            .iter()
            .zip(SIZES)
            .map(|(&n, z)| n * z as usize)
            .sum::<usize>()
            >> 20;
        std::thread::sleep(std::time::Duration::from_secs(3));
        let idle = private_mb();
        let blocks_idle = cached_blocks();
        println!("by size (1.06 MB, 4.06 MB, 4K frame): idle {:?}", by_size());
        let (n, b, p) = (
            made.load(Ordering::Relaxed),
            bad.load(Ordering::Relaxed),
            peak.load(Ordering::Relaxed),
        );
        // the cache keeps at most 64 MB; after 2 s idle it holds nothing
        // (nothing alive now: blocks of the test's sizes are the cache's, at most 3 per size and
        // 64 MB, none after 2 s idle)
        // (regions of these sizes that existed before the test, thread stacks and heaps, count in
        // all three numbers)
        let ok = b == 0
            && blocks_after <= blocks_start + 9
            && cached_mb_after <= 64
            && blocks_idle <= blocks_start;
        println!(
            "mfbufstress {} threads={THREADS} buffers={n} bad={b} private_mb_start={start} peak={p} after={after} idle={idle} blocks_start={blocks_start} blocks_after={blocks_after} blocks_idle={blocks_idle} cached_mb_after={cached_mb_after}",
            if ok { "ok" } else { "FAIL" }
        );
        if ok { 0 } else { 1 }
    }
}
