//! Held commits on a real Metal queue. Every test skips itself unless the host's GPU lock is held.
//!
//! One at a time, under the lock:
//! `scripts/with-lock.sh gpu-tests cargo test -p vmmate-gpuwait --features gpu-tests --test gpu <name> -- --exact --test-threads=1`
#![cfg(target_os = "macos")]

use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{Encode, Encoding, msg_send};
use vmmate_gpuwait::HeldCommits;

const LONG: Duration = Duration::from_secs(5);

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> *mut AnyObject;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NSRange(usize, usize);

// SAFETY: two NSUIntegers, as Foundation declares it.
unsafe impl Encode for NSRange {
    const ENCODING: Encoding = Encoding::Struct("_NSRange", &[usize::ENCODING, usize::ENCODING]);
}

struct Gpu {
    device: Retained<AnyObject>,
    queue: Retained<AnyObject>,
}

struct Work {
    cb: Retained<AnyObject>,
    _buffer: Retained<AnyObject>,
}

// SAFETY: a command buffer is encoded by one thread and then only committed or read.
unsafe impl Send for Work {}

impl Gpu {
    fn new() -> Self {
        // SAFETY: MTLCreateSystemDefaultDevice returns a retained device.
        let device = unsafe { Retained::from_raw(MTLCreateSystemDefaultDevice()) }.unwrap();
        // SAFETY: a method of MTLDevice.
        let queue: Option<Retained<AnyObject>> = unsafe { msg_send![&*device, newCommandQueue] };
        Self {
            device,
            queue: queue.unwrap(),
        }
    }

    /// A command buffer that fills a small shared buffer with 0x5a.
    fn work(&self) -> Work {
        autoreleasepool(|_| {
            // SAFETY: documented Metal methods with arguments of their types; the encoder is ended
            // before the command buffer is used again.
            unsafe {
                let buffer: Option<Retained<AnyObject>> =
                    msg_send![&*self.device, newBufferWithLength: 64usize, options: 0usize];
                let buffer = buffer.unwrap();
                let cb: Option<Retained<AnyObject>> = msg_send![&*self.queue, commandBuffer];
                let cb = cb.unwrap();
                let blit: Option<Retained<AnyObject>> = msg_send![&*cb, blitCommandEncoder];
                let blit = blit.unwrap();
                let _: () =
                    msg_send![&*blit, fillBuffer: &*buffer, range: NSRange(0, 64), value: 0x5au8];
                let _: () = msg_send![&*blit, endEncoding];
                Work {
                    cb,
                    _buffer: buffer,
                }
            }
        })
    }
}

impl Work {
    fn commit(&self) {
        // SAFETY: a method of MTLCommandBuffer, called once.
        unsafe { msg_send![&*self.cb, commit] }
    }

    /// Waits for the end by reading the status, so a stuck GPU fails the test instead of hanging it.
    fn finish(&self) -> bool {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            // SAFETY: a property of MTLCommandBuffer.
            let status: usize = unsafe { msg_send![&*self.cb, status] };
            match status {
                4 => return true,
                5 => return false,
                _ => assert!(Instant::now() < end, "the command buffer is stuck"),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn a_held_commit_never_waits_on_the_gpu() {
    vmmate_gpulock::gpu_test_guard!();
    let gpu = Gpu::new();
    let held = HeldCommits::start().unwrap();
    let owner = held.owner();
    let (work, after) = (gpu.work(), gpu.work());
    let (cb, after_cb) = (work.cb.clone(), after.cb.clone());
    let (own, own_after) = (
        Work {
            cb,
            _buffer: work._buffer.clone(),
        },
        Work {
            cb: after_cb,
            _buffer: after._buffer.clone(),
        },
    );
    let (_, signaller) = held.hold(&owner, LONG, move |_| own.commit()).unwrap();
    held.submit(move || own_after.commit());
    // SAFETY: a property of MTLCommandBuffer.
    let status: usize = unsafe { msg_send![&*after.cb, status] };
    assert_eq!(status, 0, "committed ahead of the held one");
    signaller.signal();
    assert!(held.wait_idle(LONG));
    assert!(work.finish() && after.finish());
}
