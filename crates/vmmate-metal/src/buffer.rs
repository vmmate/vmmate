//! MTLBuffer in shared storage: on Apple Silicon unified memory the CPU and GPU see the
//! same pages, so uploads and readbacks are plain memcpys into `contents` (no staging, no
//! didModifyRange). Synchronising CPU writes with GPU work still in flight is the caller's
//! job (D3D map/discard semantics live on the d3d side).

use crate::{Device, Id, Sel};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

/// MTLBuffers this process made through vmmate-metal (every constructor).
static CREATED: AtomicU64 = AtomicU64::new(0);

/// MTLBuffers made so far in this process (a profile counter: the executor's steady state
/// should make none).
pub fn buffers_created() -> u64 {
    CREATED.load(Ordering::Relaxed)
}

pub(crate) fn count_created() {
    CREATED.fetch_add(1, Ordering::Relaxed);
}

/// MTLResourceStorageModeShared | MTLResourceCPUCacheModeDefaultCache.
const SHARED: usize = 0;
/// MTLResourceStorageModeShared | MTLResourceCPUCacheModeWriteCombined.
const SHARED_WRITE_COMBINED: usize = 1;
/// MTLResourceHazardTrackingModeUntracked (MTLHazardTrackingModeUntracked 1 <<
/// MTLResourceHazardTrackingModeShift 8).
const UNTRACKED: usize = 1 << 8;

/// A GPU buffer in shared (CPU-visible) memory.
pub struct Buffer(Id);
owned!(Buffer);

impl Clone for Buffer {
    /// Another +1 reference to the same MTLBuffer.
    fn clone(&self) -> Buffer {
        Buffer(crate::retain(self.0))
    }
}

impl Device {
    /// A zero-filled buffer of `len` bytes.
    pub fn new_buffer(&self, len: usize) -> Result<Buffer, String> {
        self.new_buffer_options(len, SHARED)
    }

    /// A zero-filled, write-combined shared buffer of `len` bytes: fast for the CPU to write in
    /// order, slow to read back (records the CPU writes and only the GPU reads).
    pub fn new_write_combined_buffer(&self, len: usize) -> Result<Buffer, String> {
        self.new_buffer_options(len, SHARED_WRITE_COMBINED)
    }

    /// [`Device::new_buffer`] without Metal's hazard tracking: for memory whose users need no
    /// ordering between encoders, such as counters the GPU only adds to with atomics and the CPU
    /// reads after the command buffers complete (tracking would order every encoder declaring a
    /// write to it).
    pub fn new_buffer_untracked(&self, len: usize) -> Result<Buffer, String> {
        self.new_buffer_options(len, SHARED | UNTRACKED)
    }

    /// G1: a buffer without Metal's hazard tracking whose accesses the dependency engine of an
    /// [`crate::Queue::enable_untracked`] queue orders instead ([`crate::untracked`]).
    pub fn new_buffer_ordered(
        &self,
        len: usize,
        hazards: crate::untracked::Hazards,
    ) -> Result<Buffer, String> {
        let b = self.new_buffer_options(len, SHARED | UNTRACKED)?;
        crate::untracked::register(b.0, b.0 as usize, hazards);
        Ok(b)
    }

    /// [`Device::new_buffer_with_bytes`] ordered by the engine ([`Device::new_buffer_ordered`]).
    pub fn new_buffer_with_bytes_ordered(&self, bytes: &[u8]) -> Result<Buffer, String> {
        let b = self.buffer_with_bytes(bytes, SHARED | UNTRACKED)?;
        crate::untracked::register(b.0, b.0 as usize, crate::untracked::Hazards::Ordered);
        Ok(b)
    }

    fn new_buffer_options(&self, len: usize, options: usize) -> Result<Buffer, String> {
        if len == 0 {
            return Err("zero-length buffer".into());
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize) -> Id);
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        let t0 = crate::timing::start();
        // SAFETY: newBufferWithLength:options: returns a +1 MTLBuffer or nil.
        let b = unsafe {
            f(
                self.raw(),
                sel!("newBufferWithLength:options:"),
                len,
                options,
            )
        };
        crate::timing::created(t0);
        if b.is_null() {
            return Err(format!("newBufferWithLength({len}) failed"));
        }
        count_created();
        Ok(Buffer(b))
    }

    /// A buffer initialised with a copy of `bytes`.
    pub fn new_buffer_with_bytes(&self, bytes: &[u8]) -> Result<Buffer, String> {
        self.buffer_with_bytes(bytes, SHARED)
    }

    fn buffer_with_bytes(&self, bytes: &[u8], options: usize) -> Result<Buffer, String> {
        if bytes.is_empty() {
            return Err("zero-length buffer".into());
        }
        vmmate_bstats::unix::add(vmmate_bstats::col::COPY_BYTES, bytes.len() as u64);
        vmmate_bstats::unix::add(vmmate_bstats::col::COPY_INIT_BYTES, bytes.len() as u64);
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize) -> Id);
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        let t0 = crate::timing::start();
        // SAFETY: newBufferWithBytes:length:options: copies `len` bytes from a valid slice
        // and returns a +1 MTLBuffer or nil.
        let b = unsafe {
            f(
                self.raw(),
                sel!("newBufferWithBytes:length:options:"),
                bytes.as_ptr().cast(),
                bytes.len(),
                options,
            )
        };
        crate::timing::created(t0);
        if b.is_null() {
            return Err(format!("newBufferWithBytes({}) failed", bytes.len()));
        }
        count_created();
        Ok(Buffer(b))
    }
}

impl Device {
    /// A buffer over memory the caller already owns (no copy, no allocation): the GPU
    /// reads and writes `ptr..ptr + len` directly, e.g. a page-aligned shared file mapping
    /// another process reads (`newBufferWithBytesNoCopy:`; Metal frees nothing).
    ///
    /// # Safety
    /// `ptr` is page-aligned and `len` a non-zero multiple of the page size; the range is
    /// mapped readable and writable and stays mapped until this buffer and every command
    /// buffer that used it have been released (Metal does not keep the pages alive).
    pub unsafe fn new_buffer_no_copy(&self, ptr: *mut u8, len: usize) -> Result<Buffer, String> {
        if ptr.is_null() || len == 0 {
            return Err("empty no-copy buffer".into());
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, *mut c_void, usize, usize, Id) -> Id);
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        let t0 = crate::timing::start();
        // SAFETY: caller contract (aligned, mapped range); nil deallocator block; returns
        // a +1 MTLBuffer or nil (misaligned or unmappable memory).
        let b = unsafe {
            f(
                self.raw(),
                sel!("newBufferWithBytesNoCopy:length:options:deallocator:"),
                ptr.cast(),
                len,
                SHARED,
                std::ptr::null_mut(),
            )
        };
        crate::timing::created(t0);
        if b.is_null() {
            return Err(format!("newBufferWithBytesNoCopy({len}) failed"));
        }
        count_created();
        Ok(Buffer(b))
    }
}

impl Buffer {
    /// Wraps a +1 `MTLBuffer`.
    pub(crate) fn from_raw(raw: Id) -> Buffer {
        Buffer(raw)
    }

    pub fn len(&self) -> usize {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[MTLBuffer length] on a live buffer.
        unsafe { f(self.0, sel!("length")) }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The buffer's GPU virtual address (`-[MTLBuffer gpuAddress]`, macOS 13+): what a
    /// `device T *` field of an argument buffer or a heap record holds (bindless, d3d12.md
    /// 12.18).
    pub fn gpu_address(&self) -> u64 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u64);
        // SAFETY: -[MTLBuffer gpuAddress] on a live buffer.
        unsafe { f(self.0, sel!("gpuAddress")) }
    }

    /// CPU address of the buffer's storage (valid for `len()` bytes while `self` lives).
    pub fn contents(&self) -> *mut u8 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> *mut c_void);
        // SAFETY: -[MTLBuffer contents] on a shared-storage buffer is non-null.
        unsafe { f(self.0, sel!("contents")) }.cast()
    }

    fn check(&self, offset: usize, n: usize) -> Result<(), String> {
        let len = self.len();
        match offset.checked_add(n) {
            Some(end) if end <= len => Ok(()),
            _ => Err(format!("range {offset}+{n} outside buffer of {len} bytes")),
        }
    }

    /// A new buffer holding a copy of this one's current CPU-visible contents.
    pub fn duplicate(&self, dev: &Device) -> Result<Buffer, String> {
        // SAFETY: `contents` is valid for `len` bytes while `self` lives; the slice is
        // only read (copied by newBufferWithBytes) during the call.
        let bytes = unsafe { std::slice::from_raw_parts(self.contents(), self.len()) };
        dev.new_buffer_with_bytes(bytes)
    }

    /// Copy the first `len` bytes of `src` to the start of this buffer (CPU, shared
    /// memory: neither may be written by the GPU meanwhile).
    pub fn copy_from(&self, src: &Buffer, len: usize) -> Result<(), String> {
        src.check(0, len)?;
        self.check(0, len)?;
        // SAFETY: both ranges checked; distinct buffers never overlap (same buffer: a
        // self-copy of identical bytes).
        unsafe { std::ptr::copy(src.contents(), self.contents(), len) };
        Ok(())
    }

    /// Copy `bytes` into the buffer at `offset`.
    pub fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), String> {
        self.check(offset, bytes.len())?;
        // SAFETY: range checked against the buffer length; `bytes` cannot overlap GPU
        // memory owned by this buffer (it is a Rust slice we were handed).
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.contents().add(offset), bytes.len())
        };
        Ok(())
    }

    /// Zero `n` bytes at `offset` (CPU, shared memory: the GPU must not use the range).
    pub fn zero(&self, offset: usize, n: usize) -> Result<(), String> {
        self.check(offset, n)?;
        // SAFETY: range checked against the buffer length.
        unsafe { std::ptr::write_bytes(self.contents().add(offset), 0, n) };
        Ok(())
    }

    /// Copy `out.len()` bytes from the buffer at `offset` into `out`.
    pub fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), String> {
        self.check(offset, out.len())?;
        // SAFETY: range checked against the buffer length.
        unsafe {
            std::ptr::copy_nonoverlapping(self.contents().add(offset), out.as_mut_ptr(), out.len())
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Device, Pool};

    /// Bindless handles (d3d12.md 12.18): distinct live buffers have distinct non-zero GPU
    /// addresses; textures non-zero resource IDs.
    #[test]
    fn gpu_addresses_and_resource_ids() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let (a, b) = (dev.new_buffer(64).unwrap(), dev.new_buffer(64).unwrap());
        assert!(a.gpu_address() != 0 && b.gpu_address() != 0);
        assert_ne!(a.gpu_address(), b.gpu_address());
        let t = dev
            .new_texture_2d(
                crate::PixelFormat::Rgba8Unorm,
                4,
                4,
                crate::TextureUsage::SHADER_READ,
                crate::StorageMode::Shared,
            )
            .unwrap();
        assert_ne!(t.gpu_resource_id(), 0);
        let s = dev
            .new_sampler_for_argument_buffers(&crate::SamplerDesc::default())
            .unwrap();
        assert_ne!(s.gpu_resource_id(), 0);
    }

    #[test]
    fn buffer_round_trips_bytes_and_rejects_out_of_range() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let init: Vec<u8> = (0..=255u8).collect();
        let b = dev.new_buffer_with_bytes(&init).unwrap();
        assert_eq!(b.len(), 256);
        let mut out = [0u8; 256];
        b.read(0, &mut out).unwrap();
        assert_eq!(&out[..], &init[..]);

        b.write(250, &[1, 2, 3, 4, 5, 6]).unwrap();
        let mut tail = [0u8; 8];
        b.read(248, &mut tail).unwrap();
        assert_eq!(tail, [248, 249, 1, 2, 3, 4, 5, 6]);

        assert!(b.write(251, &[0; 6]).is_err());
        assert!(b.read(usize::MAX, &mut [0u8; 2]).is_err());
        assert!(dev.new_buffer(0).is_err());

        let z = dev.new_buffer(64).unwrap();
        let mut zs = [0xffu8; 64];
        z.read(0, &mut zs).unwrap();
        assert_eq!(zs, [0u8; 64], "new buffers are zero-filled");
    }
}

#[cfg(test)]
mod no_copy_tests {
    use crate::{
        ColorTarget, Device, Layers, Load, PixelFormat, Pool, RenderPass, StorageMode, TextureDesc,
        TextureType, TextureUsage,
    };
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    /// A shared mapping of a fresh file (the shape of a winemagic frame file).
    struct Mapped {
        ptr: *mut u8,
        len: usize,
        path: std::path::PathBuf,
    }

    impl Mapped {
        fn new(len: usize) -> Mapped {
            let path = std::env::temp_dir().join(format!(
                "vmm-nocopy-{}-{:?}.bin",
                std::process::id(),
                std::thread::current().id()
            ));
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(len as u64).unwrap();
            // SAFETY: fresh shared mapping of a file sized above; checked below.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(ptr, libc::MAP_FAILED);
            Mapped {
                ptr: ptr.cast(),
                len,
                path,
            }
        }

        /// The file's bytes, read through a separate descriptor (what another process
        /// mapping the file sees).
        fn file_bytes(&self) -> Vec<u8> {
            std::fs::read(&self.path).unwrap()
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            // SAFETY: unmapping what `new` mapped.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// The GPU writes a rendered texture straight into a shared file mapping (no CPU
    /// copy), into a sub-rectangle with the file's row pitch, and only after the CPU
    /// releases it (event gate): what a zero-copy Present into a window frame needs.
    #[test]
    fn no_copy_buffer_over_a_file_mapping_takes_gated_gpu_blits() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let ev = dev.new_shared_event().unwrap();
        const LEN: usize = 4 * 16384;
        const HEADER: usize = 128;
        const STRIDE: usize = 64; // 16 BGRX pixels per row
        let map = Mapped::new(LEN);
        // SAFETY: page-aligned mapping of LEN bytes (a multiple of the page size) that
        // outlives the buffer and the command buffer (both dropped before `map`).
        let buf = unsafe { dev.new_buffer_no_copy(map.ptr, LEN) }.unwrap();
        assert_eq!(buf.len(), LEN);
        assert_eq!(buf.contents(), map.ptr, "the buffer is the mapping");

        let tex = dev
            .new_texture(&TextureDesc {
                ty: TextureType::D2,
                format: PixelFormat::Bgra8Unorm,
                width: 8,
                height: 4,
                depth: 1,
                levels: 1,
                slices: 1,
                samples: 1,
                usage: TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
                storage: StorageMode::Private,
                cpu_optimized: false,
            })
            .unwrap();
        let mut cb = queue.command_buffer();
        cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &tex,
            load: Load::Clear([1.0, 0.0, 0.25, 1.0]),
            layers: Layers::SINGLE,
        })]));
        cb.encode_signal(&ev, 1);
        cb.encode_wait(&ev, 2);
        // texture rect (2, 1, 4x2) -> frame pixel (5, 3)
        let at = HEADER + 3 * STRIDE + 5 * 4;
        cb.blit()
            .copy_texture_to_buffer(&tex, 0, 0, (2, 1, 4, 2), &buf, at, STRIDE)
            .unwrap();
        cb.commit();
        let done = cb.completion().unwrap();
        assert!(ev.wait(1, Duration::from_secs(5)), "rendering reached");
        std::thread::sleep(Duration::from_millis(20));
        assert!(done.poll().is_none(), "the blit waits for the CPU");
        assert!(
            map.file_bytes().iter().all(|&b| b == 0),
            "nothing written yet"
        );
        // Release it from another thread (the presenter thread's role).
        std::thread::scope(|s| {
            s.spawn(|| ev.signal(2));
        });
        done.wait().unwrap();
        let file = map.file_bytes();
        let px = |x: usize, y: usize| &file[HEADER + y * STRIDE + x * 4..][..4];
        for y in 0..6 {
            for x in 0..16 {
                let inside = (5..9).contains(&x) && (3..5).contains(&y);
                let want: &[u8] = if inside { &[64, 0, 255, 255] } else { &[0; 4] };
                assert_eq!(px(x, y), want, "pixel {x},{y}");
            }
        }
        drop(cb);
        drop(done);
        drop(buf);
    }
}
