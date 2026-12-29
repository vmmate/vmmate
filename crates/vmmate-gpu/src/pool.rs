//! Recycled MTLBuffers for the executor's per-update allocations: buffers renamed by
//! `UpdateSubresource` while the GPU may read them (copy-on-write) and the staging
//! buffers of texture updates. Each used to be a fresh `newBufferWithBytes:` (an IOKit
//! call that creates a GPU resource, ~20-40 us under Rosetta): FFXIV renames ~20k
//! constant buffers a second. Here a buffer the GPU is done with goes back to a free
//! list by size class (powers of two, >= 256 bytes) and the next allocation of that class
//! reuses it (the CPU writes its shared memory directly).
//!
//! A buffer is reusable once the command buffer that was being encoded when it was
//! retired has completed (every command that could read it was encoded at or before
//! then; the queue completes in order) and nothing else holds it.

use crate::bind::Buf;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, OnceLock};
use vmmate_metal::{Buffer, Device};

/// Bytes kept in free lists at most.
const MAX_FREE_BYTES: usize = 64 << 20;
/// Retired buffers waiting for the GPU at most (older ones are dropped, not recycled).
const MAX_RETIRED: usize = 8192;
/// Smallest size class.
const MIN_CLASS: usize = 256;
/// Larger allocations are not pooled.
const MAX_CLASS: usize = 4 << 20;

#[derive(Default)]
pub(crate) struct BufferPool {
    /// (serial that must complete, buffer), in serial order.
    retired: VecDeque<(u64, Retired)>,
    free: HashMap<usize, Vec<Buffer>>,
    free_bytes: usize,
    /// Allocations served from the free lists (stats).
    pub reused: u64,
    /// Buffers retired while pinned, so never recycled (stats).
    pub pin_refusals: u64,
    /// G1: new buffers are untracked, ordered by the queue's dependency engine (the executor's
    /// D3D buffers and renames come from here).
    pub ordered: bool,
}

enum Retired {
    /// A renamed buffer: recycled when its last reference (bindings, commands' Arcs) is
    /// gone.
    Buf(Arc<Buf>),
    Raw(Buffer),
}

/// A buffer the pool does not keep (`VMMATE_GPU_DRAWCOST` `release`): released on a
/// utility-QoS thread ([`release_later`]), so the IOKit teardown of its memory
/// (`ioGPUResourceFinalize`, about a tenth of the executor thread in one sample) leaves the
/// executor; off, released here as before. Either way only the last reference goes: a command
/// buffer that still reads it holds its own.
fn let_go(b: Buffer) {
    if crate::drawcost::on(crate::drawcost::Cut::Release) {
        release_later(b);
    }
}

/// Bytes handed to the release thread and not yet released, at most (a starved utility thread
/// must not pile up GPU memory: past it buffers are released by the caller).
const MAX_PENDING_BYTES: usize = 256 << 20;
static PENDING_BYTES: AtomicUsize = AtomicUsize::new(0);
/// Buffers the release thread released (tests).
static RELEASED: AtomicU64 = AtomicU64::new(0);

/// Hands `b` to the release thread; false when it was released here instead (no thread, or
/// [`MAX_PENDING_BYTES`] already queued).
fn release_later(b: Buffer) -> bool {
    static TX: OnceLock<Option<Sender<Buffer>>> = OnceLock::new();
    let len = b.len();
    if PENDING_BYTES.fetch_add(len, Ordering::Relaxed) + len > MAX_PENDING_BYTES {
        PENDING_BYTES.fetch_sub(len, Ordering::Relaxed);
        return false;
    }
    let tx = TX.get_or_init(|| {
        let (tx, rx) = channel::<Buffer>();
        std::thread::Builder::new()
            .name("vmmate-gpu-release".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                // SAFETY: plain call on the current thread (housekeeping: below the frame's threads).
                unsafe {
                    libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
                }
                while let Ok(first) = rx.recv() {
                    let _pool = vmmate_metal::Pool::new();
                    for b in std::iter::once(first).chain(rx.try_iter()) {
                        let n = b.len();
                        drop(b);
                        PENDING_BYTES.fetch_sub(n, Ordering::Relaxed);
                        RELEASED.fetch_add(1, Ordering::Release);
                    }
                }
            })
            .ok()
            .map(|_| tx)
    });
    // (a send error hands the buffer back inside the error: released here)
    let sent = tx.as_ref().is_some_and(|tx| tx.send(b).is_ok());
    if !sent {
        PENDING_BYTES.fetch_sub(len, Ordering::Relaxed);
    }
    sent
}

fn class(len: usize) -> Option<usize> {
    let c = len.max(MIN_CLASS).checked_next_power_of_two()?;
    (c <= MAX_CLASS).then_some(c)
}

impl BufferPool {
    /// A buffer of at least `len` bytes with unspecified contents.
    pub fn take(&mut self, dev: &Device, len: usize) -> Result<Buffer, String> {
        let Some(c) = class(len) else {
            return self.fresh(dev, len);
        };
        if let Some(b) = self.free.get_mut(&c).and_then(Vec::pop) {
            self.free_bytes -= c;
            self.reused += 1;
            return Ok(b);
        }
        self.fresh(dev, c)
    }

    fn fresh(&self, dev: &Device, len: usize) -> Result<Buffer, String> {
        if self.ordered {
            dev.new_buffer_ordered(len, vmmate_metal::untracked::Hazards::Ordered)
        } else {
            dev.new_buffer(len)
        }
    }

    /// A buffer holding `bytes` (at offset 0).
    pub fn with_bytes(&mut self, dev: &Device, bytes: &[u8]) -> Result<Buffer, String> {
        let b = self.take(dev, bytes.len().max(1))?;
        b.write(0, bytes)?;
        Ok(b)
    }

    /// `b` is no longer used by commands encoded after the one that signals `serial`.
    pub fn retire_buf(&mut self, serial: u64, b: Arc<Buf>) {
        // never producer memory, aliased views or placement-heap memory (other resources
        // alias it)
        if b.external || b.heap.is_some() {
            return;
        }
        if b.is_pinned() {
            self.pin_refusals += 1;
            return;
        }
        self.push(serial, Retired::Buf(b));
    }

    /// A staging buffer the command buffer that signals `serial` reads.
    pub fn retire_raw(&mut self, serial: u64, b: Buffer) {
        self.push(serial, Retired::Raw(b));
    }

    fn push(&mut self, serial: u64, r: Retired) {
        if self.retired.len() >= MAX_RETIRED {
            match self.retired.pop_front() {
                Some((_, Retired::Raw(b))) => let_go(b),
                Some((_, Retired::Buf(b))) => {
                    if let Ok(b) = Arc::try_unwrap(b) {
                        let_go(b.buffer);
                    }
                }
                None => {}
            }
        }
        self.retired.push_back((serial, r));
    }

    /// Moves every retired buffer the GPU is done with (`completed`) to the free lists.
    pub fn collect(&mut self, completed: u64) {
        while self.retired.front().is_some_and(|(s, _)| *s <= completed) {
            let Some((_, r)) = self.retired.pop_front() else {
                break;
            };
            let buffer = match r {
                Retired::Raw(b) => b,
                Retired::Buf(b) => match Arc::try_unwrap(b) {
                    Ok(b) => b.buffer,
                    Err(_) => continue, // still bound somewhere: dropped when that ends
                },
            };
            let Some(c) = class(buffer.len()).filter(|&c| c == buffer.len()) else {
                let_go(buffer); // not one of ours (created at an exact size)
                continue;
            };
            if self.free_bytes + c > MAX_FREE_BYTES {
                let_go(buffer);
                continue;
            }
            self.free_bytes += c;
            self.free.entry(c).or_default().push(buffer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_come_back_only_after_their_serial_and_last_reference() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let mut p = BufferPool::default();
        let a = p.with_bytes(&dev, &[1, 2, 3]).unwrap();
        assert_eq!(a.len(), 256, "size class");
        let a_ptr = a.contents();
        p.retire_raw(5, a);
        p.collect(4);
        let b = p.take(&dev, 200).unwrap();
        assert_ne!(b.contents(), a_ptr, "serial 5 not complete: fresh buffer");
        p.collect(5);
        let c = p.take(&dev, 100).unwrap();
        assert_eq!(c.contents(), a_ptr, "recycled");
        assert_eq!(p.reused, 1);
        // A renamed buffer still referenced is not recycled.
        let buf = Arc::new(Buf::new(b, 200, 0));
        let held = buf.clone();
        p.retire_buf(7, buf);
        p.collect(9);
        assert!(p.free.values().all(Vec::is_empty));
        drop(held);
        // Large allocations are exact and never pooled.
        let big = p.take(&dev, MAX_CLASS + 1).unwrap();
        assert_eq!(big.len(), MAX_CLASS + 1);
        p.retire_raw(10, big);
        p.collect(10);
        assert!(p.free.values().all(Vec::is_empty));
    }

    /// `release`: a buffer handed to the release thread is released there, and past
    /// the pending cap the caller releases it itself.
    #[test]
    fn release_later_releases_and_caps() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let before = RELEASED.load(Ordering::Acquire);
        assert!(release_later(dev.new_buffer(1 << 20).unwrap()));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // (buffers an earlier test let go may be queued ahead of this one)
        while RELEASED.load(Ordering::Acquire) == before
            || PENDING_BYTES.load(Ordering::Relaxed) != 0
        {
            assert!(
                std::time::Instant::now() < until,
                "release thread released nothing"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(PENDING_BYTES.load(Ordering::Relaxed), 0);
        PENDING_BYTES.fetch_add(MAX_PENDING_BYTES, Ordering::Relaxed);
        let released = RELEASED.load(Ordering::Acquire);
        assert!(
            !release_later(dev.new_buffer(4096).unwrap()),
            "over the cap"
        );
        PENDING_BYTES.fetch_sub(MAX_PENDING_BYTES, Ordering::Relaxed);
        assert_eq!(PENDING_BYTES.load(Ordering::Relaxed), 0);
        assert_eq!(RELEASED.load(Ordering::Acquire), released);
    }

    /// With the cut off a let-go buffer never reaches the release thread.
    #[test]
    fn let_go_off_releases_in_place() {
        vmmate_gpulock::gpu_test_guard!();
        if crate::drawcost::on(crate::drawcost::Cut::Release) {
            return;
        }
        let dev = Device::system_default().expect("Metal device");
        let released = RELEASED.load(Ordering::Acquire);
        let_go(dev.new_buffer(4096).unwrap());
        assert_eq!(PENDING_BYTES.load(Ordering::Relaxed), 0);
        assert_eq!(RELEASED.load(Ordering::Acquire), released);
    }

    /// `release` microbench (by hand, `--ignored --nocapture`, with and without
    /// `VMMATE_GPU_DRAWCOST=release`): the caller's time to let unpooled 6 MiB buffers go,
    /// written through first as an app's dynamic buffers are.
    #[test]
    #[ignore]
    fn bench_let_go_large() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let mut p = BufferPool::default();
        let fill = vec![1u8; 6 << 20];
        let (rounds, per) = (8u64, 32u64);
        let mut spent = std::time::Duration::ZERO;
        for round in 0..rounds {
            for i in 0..per {
                let b = dev.new_buffer(fill.len()).unwrap();
                b.write(0, &fill).unwrap();
                p.retire_raw(round * per + i, b);
            }
            let t = std::time::Instant::now();
            p.collect(u64::MAX);
            spent += t.elapsed();
        }
        eprintln!(
            "pool let_go: {:.1} us per 6 MiB buffer on the caller (release cut {})",
            spent.as_secs_f64() * 1e6 / (rounds * per) as f64,
            crate::drawcost::on(crate::drawcost::Cut::Release)
        );
    }
}
