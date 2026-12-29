//! Clears on a real Metal device. Every test skips itself unless the host's GPU lock is held.
//!
//! `scripts/with-lock.sh gpu-tests cargo test -p vmmate-gpuclear --features gpu-tests --test gpu -- --test-threads=1`
#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use vmmate_gpuclear::metal::ClearPipeline;
use vmmate_gpuclear::{BufferView, ClearValue, Pattern, ViewFormat, plan_clear};

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> *mut AnyObject;
}

const LEN: usize = 256;
const SHARED: usize = 0;
const PRIVATE: usize = 2 << 4;

fn ptr(o: &AnyObject) -> NonNull<c_void> {
    NonNull::from(o).cast()
}

struct Gpu {
    device: Retained<AnyObject>,
    queue: Retained<AnyObject>,
    pipeline: ClearPipeline,
}

impl Gpu {
    fn new() -> Self {
        // SAFETY: MTLCreateSystemDefaultDevice returns a retained device, and the rest are its methods.
        unsafe {
            let device = Retained::from_raw(MTLCreateSystemDefaultDevice()).unwrap();
            let queue: Option<Retained<AnyObject>> = msg_send![&*device, newCommandQueue];
            let pipeline = ClearPipeline::new(ptr(&device)).unwrap();
            Self {
                device,
                queue: queue.unwrap(),
                pipeline,
            }
        }
    }

    fn buffer(&self, options: usize) -> Retained<AnyObject> {
        // SAFETY: a method of MTLDevice.
        let b: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*self.device, newBufferWithLength: LEN, options: options] };
        b.unwrap()
    }

    /// One command buffer: write `before` to a private buffer, clear a view of it, read it back.
    fn write_clear_read(&self, before: &[u8; LEN], view: BufferView, v: ClearValue) -> Vec<u8> {
        let plan = plan_clear(view, LEN as u64, v).unwrap();
        let (upload, target, readback) = (
            self.buffer(SHARED),
            self.buffer(PRIVATE),
            self.buffer(SHARED),
        );
        autoreleasepool(|_| {
            // SAFETY: documented Metal methods with arguments of their types; the shared buffers are
            // LEN bytes long and are touched only while the GPU does not use them.
            unsafe {
                let p: *mut c_void = msg_send![&*upload, contents];
                std::ptr::copy_nonoverlapping(before.as_ptr(), p.cast(), LEN);
                let cb: Option<Retained<AnyObject>> = msg_send![&*self.queue, commandBuffer];
                let cb = cb.unwrap();
                copy(&cb, &upload, &target);
                let cleared = self.pipeline.encode(ptr(&cb), ptr(&target), &plan).unwrap();
                assert_eq!(cleared, view.len);
                copy(&cb, &target, &readback);
                let _: () = msg_send![&*cb, commit];
                let end = Instant::now() + Duration::from_secs(20);
                loop {
                    let status: usize = msg_send![&*cb, status];
                    assert_ne!(status, 5, "the command buffer failed");
                    if status == 4 {
                        break;
                    }
                    assert!(Instant::now() < end, "the command buffer is stuck");
                    std::thread::sleep(Duration::from_millis(1));
                }
                let p: *mut c_void = msg_send![&*readback, contents];
                std::slice::from_raw_parts(p.cast::<u8>(), LEN).to_vec()
            }
        })
    }
}

/// # Safety
/// `cb` is an uncommitted command buffer without an encoder; both buffers have LEN bytes.
unsafe fn copy(cb: &AnyObject, from: &AnyObject, to: &AnyObject) {
    // SAFETY: documented Metal methods with arguments of their types.
    unsafe {
        let blit: Option<Retained<AnyObject>> = msg_send![cb, blitCommandEncoder];
        let blit = blit.unwrap();
        let _: () = msg_send![
            &*blit,
            copyFromBuffer: from,
            sourceOffset: 0usize,
            toBuffer: to,
            destinationOffset: 0usize,
            size: LEN
        ];
        let _: () = msg_send![&*blit, endEncoding];
    }
}

#[test]
fn write_clear_read_in_one_command_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let gpu = Gpu::new();
    let before: [u8; LEN] = std::array::from_fn(|i| i as u8 ^ 0xa5);
    for value in [
        [0; 4],
        [0x7f7f_7f7f; 4],
        [0x0403_0201, 0x0807_0605, 0x0c0b_0a09, 0x100f_0e0d],
    ] {
        let value = ClearValue::Uint(value);
        // elements of 1, 2, 4, 8, 12 and 16 bytes, and a packed one
        for dxgi in [62, 57, 42, 17, 7, 3, 26] {
            let format = ViewFormat::Typed(dxgi);
            let element = Pattern::new(format, value).unwrap().bytes().to_vec();
            let size = element.len() as u64;
            // on and off a multiple of 4 at the start and, for small elements, at the end
            for (first, count) in [(0, 256 / size), (1, 1), (1, 7), (3, 10)] {
                let (offset, len) = (first * size, count * size);
                let view = BufferView {
                    format,
                    offset,
                    len,
                };
                let got = gpu.write_clear_read(&before, view, value);
                let mut want = before.to_vec();
                for k in 0..len as usize {
                    want[offset as usize + k] = element[k % element.len()];
                }
                assert_eq!(got, want, "format {dxgi} at {offset}, {len} bytes");
            }
        }
    }
}
