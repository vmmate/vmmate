//! Compute pipelines and the compute encoder: small GPU-side fix-ups between blits (e.g.
//! swapping the red and blue channels of an RGBA image copied into a BGRX window frame,
//! which a blit cannot do).

use crate::{Buffer, CommandBuffer, Device, Function, Id, Pool, Sel, description, release, retain};
use std::ffi::c_void;

/// A compiled compute kernel.
pub struct ComputePipeline(Id);
owned!(ComputePipeline);

impl Device {
    /// A compute pipeline for kernel function `f`, retried once after a compiler-service
    /// interruption ([`crate::compiler_interrupted`]).
    pub fn new_compute_pipeline(&self, f: &Function) -> Result<ComputePipeline, String> {
        crate::retry_interrupted(|| self.new_compute_pipeline_once(f))
    }

    /// [`Device::new_compute_pipeline`] without the retry (a caller that has a fallback of its
    /// own, such as vmmate-gpu's AIR builds).
    pub fn new_compute_pipeline_once(&self, f: &Function) -> Result<ComputePipeline, String> {
        let _pool = Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        let tc = crate::timing::start();
        // SAFETY: newComputePipelineStateWithFunction:error: with a live function and a
        // valid out-pointer; returns +1 or nil with an autoreleased error.
        let p = unsafe {
            new(
                self.raw(),
                sel!("newComputePipelineStateWithFunction:error:"),
                f.raw(),
                &mut err,
            )
        };
        crate::timing::compiled(tc);
        if p.is_null() {
            return Err(description(err));
        }
        if crate::labels_on() {
            let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
            // SAFETY: -[MTLFunction name] on a live function (an autoreleased NSString,
            // read before `_pool` drains).
            let name = unsafe { crate::ns_str(get(f.raw(), sel!("name"))) };
            if let Ok(mut m) = kernel_names().lock() {
                m.insert(p as usize, name);
            }
        }
        Ok(ComputePipeline(p))
    }
}

/// Kernel function names by pipeline, for encoder labels (`VMMATE_GPU_LABELS=1` only; a
/// freed pipeline's address may name a later one: diagnostics only).
fn kernel_names() -> &'static std::sync::Mutex<std::collections::HashMap<usize, String>> {
    static M: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, String>>> =
        std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

impl ComputePipeline {
    /// Names this kernel in encoder labels instead of its function name (`VMMATE_GPU_LABELS=1`
    /// only: translated kernels are all `cs_main`; the executor names them by shader hash).
    pub fn set_label_name(&self, name: String) {
        if crate::labels_on()
            && let Ok(mut m) = kernel_names().lock()
        {
            m.insert(self.0 as usize, name);
        }
    }

    /// Most threads one threadgroup of this kernel may have.
    pub fn max_threads(&self) -> usize {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[MTLComputePipelineState maxTotalThreadsPerThreadgroup].
        unsafe { f(self.0, sel!("maxTotalThreadsPerThreadgroup")) }
    }

    /// The SIMD width (threadgroup widths should be a multiple of it).
    pub fn thread_width(&self) -> usize {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[MTLComputePipelineState threadExecutionWidth].
        unsafe { f(self.0, sel!("threadExecutionWidth")) }
    }
}

/// MTLSize, passed by value (3 NSUIntegers; no struct return involved).
#[repr(C)]
#[derive(Clone, Copy)]
struct Size([usize; 3]);

/// Records compute dispatches. Owned by its [`CommandBuffer`], which ends it. The second field:
/// its sample slots' entry and kernel tags (`VMMATE_GPU_PASS_TIMES`; None when off).
pub struct ComputeEncoder(
    Id,
    pub(crate) Option<Box<crate::counters::Open>>,
    /// G1's view of the dependency engine (None: the queue tracks hazards itself).
    pub(crate) Option<Box<crate::untracked::Enc>>,
);

impl Drop for ComputeEncoder {
    fn drop(&mut self) {
        if let Some(mut u) = self.2.take() {
            u.finish(self.0);
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: every encoder is ended exactly once, then our reference released.
        unsafe { f(self.0, sel!("endEncoding")) };
        release(self.0);
    }
}

impl CommandBuffer {
    /// The compute encoder, opening one (and ending the open encoder) if needed.
    pub fn compute(&mut self) -> &mut ComputeEncoder {
        assert!(!self.committed, "encoding into a committed command buffer");
        if self.compute.is_none() {
            self.end_encoding();
            let ut = self.ut_open(crate::untracked::Kind::Compute);
            let sampled = crate::counters::slots(self, crate::counters::Kind::Compute, None);
            let _pool = Pool::new();
            let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
            let with = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
            // SAFETY: -[MTLCommandBuffer computeCommandEncoder] (or ...WithDescriptor: with a
            // serial compute pass descriptor sampling into free slots) with no encoder open
            // returns an autoreleased encoder, retained before `_pool` drains.
            let e = unsafe {
                match sampled {
                    Some((buf, first, _)) => with(
                        self.raw,
                        sel!("computeCommandEncoderWithDescriptor:"),
                        crate::counters::encoder_pass(crate::counters::Kind::Compute, buf, first),
                    ),
                    None => f(self.raw, sel!("computeCommandEncoder")),
                }
            };
            assert!(!e.is_null(), "computeCommandEncoder returned nil");
            vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
            if crate::labels_on() {
                crate::set_label(e, "C");
            }
            self.compute = Some(ComputeEncoder(
                retain(e),
                sampled.map(|s| Box::new(s.2)),
                ut,
            ));
        }
        self.compute.as_mut().expect("just opened")
    }

    /// Whether a compute encoder is open (its bindings are still in effect).
    pub fn in_compute(&self) -> bool {
        self.compute.is_some()
    }
}

/// The slot ids of texture binds in [crate::untracked::Enc::compute_bind] (buffers use the index).
const TEXTURE_SLOT: u32 = 1 << 16;

/// `memoryBarrierWithScope:` (buffers | textures): a dispatch that may touch what an earlier
/// dispatch of the same encoder touched sees its writes (G1: untracked resources).
fn memory_barrier(raw: Id) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, usize));
    // SAFETY: live compute encoder; MTLBarrierScopeBuffers 1 | Textures 2.
    unsafe { f(raw, sel!("memoryBarrierWithScope:"), 3) };
}

impl ComputeEncoder {
    /// Names a kernel (its bytecode hash) this pass dispatches, for `VMMATE_GPU_PASS_TIMES`'s
    /// attribution; nothing when sampling is off.
    pub fn tag(&mut self, cs: u64) {
        if let Some(o) = &mut self.1 {
            o.tag((cs, 0));
        }
    }

    pub fn set_pipeline(&mut self, p: &ComputePipeline) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: live encoder and pipeline (retained by the command buffer).
        unsafe { f(self.0, sel!("setComputePipelineState:"), p.0) };
        if crate::labels_on() {
            // the encoder's label lists its kernels (first use order, at most a few)
            let name = kernel_names()
                .lock()
                .ok()
                .and_then(|m| m.get(&(p.0 as usize)).cloned());
            let _pool = Pool::new();
            let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
            // SAFETY: -[MTLCommandEncoder label] on a live encoder (autoreleased or nil).
            let cur = unsafe { crate::ns_str(get(self.0, sel!("label"))) };
            let name = name.unwrap_or_else(|| "?".into());
            if !cur.split(' ').any(|w| w == name) && cur.len() < 200 {
                crate::set_label(self.0, &format!("{cur} {name}"));
            }
        }
    }

    /// Binds `buffer` from byte `offset` at `[[buffer(index)]]`.
    pub fn set_buffer(&mut self, index: u32, buffer: &Buffer, offset: usize) -> Result<(), String> {
        if offset >= buffer.len() {
            return Err(format!(
                "buffer offset {offset} outside {} bytes",
                buffer.len()
            ));
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize));
        // SAFETY: live encoder and buffer; offset inside the buffer.
        unsafe {
            f(
                self.0,
                sel!("setBuffer:offset:atIndex:"),
                buffer.raw(),
                offset,
                index as usize,
            )
        };
        if let Some(u) = &mut self.2 {
            u.compute_bind(Some(buffer.raw()), index);
        }
        Ok(())
    }

    /// Small constant data (copied by Metal, at most 4 KiB) at `[[buffer(index)]]`.
    pub fn set_bytes(&mut self, index: u32, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() || bytes.len() > 4096 {
            return Err(format!("set_bytes of {} bytes", bytes.len()));
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize));
        // SAFETY: live encoder; Metal copies `len` bytes from the slice during the call.
        unsafe {
            f(
                self.0,
                sel!("setBytes:length:atIndex:"),
                bytes.as_ptr().cast(),
                bytes.len(),
                index as usize,
            )
        };
        Ok(())
    }

    /// Unbinds `[[buffer(index)]]` (nil: a later kernel of this encoder that reads the slot
    /// sees no stale binding of an earlier one).
    pub fn unset_buffer(&mut self, index: u32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize));
        // SAFETY: live encoder; a nil buffer unbinds the slot.
        unsafe {
            f(
                self.0,
                sel!("setBuffer:offset:atIndex:"),
                std::ptr::null_mut(),
                0,
                index as usize,
            )
        };
        if let Some(u) = &mut self.2 {
            u.compute_bind(None, index);
        }
    }

    /// Unbinds `[[texture(index)]]` (nil).
    pub fn unset_texture(&mut self, index: u32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: live encoder; a nil texture unbinds the slot.
        unsafe {
            f(
                self.0,
                sel!("setTexture:atIndex:"),
                std::ptr::null_mut(),
                index as usize,
            )
        };
        if let Some(u) = &mut self.2 {
            u.compute_bind(None, TEXTURE_SLOT | index);
        }
    }

    /// Binds `t` at `[[texture(index)]]` (index < 128).
    pub fn set_texture(&mut self, index: u32, t: &crate::Texture) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: live encoder and texture (retained by the encoder until it ends).
        unsafe { f(self.0, sel!("setTexture:atIndex:"), t.raw(), index as usize) };
        if let Some(u) = &mut self.2 {
            u.compute_bind(Some(t.raw()), TEXTURE_SLOT | index);
        }
    }

    /// `useResources:count:usage:` (see `RenderEncoder::use_resources`): resources the
    /// kernel reaches only through descriptor heap records.
    pub fn use_resources(&mut self, raw: &[Id], write: bool) {
        if raw.is_empty() {
            return;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const Id, usize, usize));
        let usage = if write { 3 } else { 1 };
        if let Some(u) = &mut self.2 {
            // every compute access counts as a write (G1: compute-to-compute overlap is not the gain)
            for &r in raw {
                u.compute_use(r);
            }
        }
        // SAFETY: live encoder; `raw` is an array of live MTLResource ids of `raw.len()`
        // elements, read during the call.
        unsafe {
            f(
                self.0,
                sel!("useResources:count:usage:"),
                raw.as_ptr(),
                raw.len(),
                usage,
            )
        };
    }

    /// Binds `s` at `[[sampler(index)]]` (index < 16).
    pub fn set_sampler(&mut self, index: u32, s: &crate::Sampler) {
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
        // SAFETY: live encoder and sampler state.
        unsafe {
            f(
                self.0,
                sel!("setSamplerState:atIndex:"),
                s.raw(),
                index as usize,
            )
        };
    }

    /// Like [`ComputeEncoder::dispatch`], with the threadgroup counts read by the GPU
    /// from three `u32`s at byte `offset` of `args` (MTLDispatchThreadgroupsIndirectArguments,
    /// D3D11's DispatchIndirect layout).
    pub fn dispatch_indirect(
        &mut self,
        args: &Buffer,
        offset: usize,
        threads: (u32, u32, u32),
    ) -> Result<(), String> {
        if !offset.is_multiple_of(4) || offset.checked_add(12).is_none_or(|e| e > args.len()) {
            return Err(format!(
                "indirect arguments at {offset} outside {} bytes",
                args.len()
            ));
        }
        if let Some(u) = &mut self.2 {
            let k = u.access(args.raw(), false, crate::untracked::WHOLE);
            if u.dispatch(k) {
                memory_barrier(self.0);
            }
            u.flush(self.0);
        }
        let (a, b, c) = threads;
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, Size));
        // SAFETY: live encoder with a pipeline set; 12 bytes of arguments inside the buffer.
        unsafe {
            f(
                self.0,
                sel!(
                    "dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:"
                ),
                args.raw(),
                offset,
                Size([a as usize, b as usize, c as usize]),
            )
        };
        Ok(())
    }

    /// Runs `groups` threadgroups of `threads` threads each (x, y, z); kernels check their
    /// own bounds against the grid they were asked to cover.
    pub fn dispatch(&mut self, groups: (u32, u32, u32), threads: (u32, u32, u32)) {
        if let Some(u) = &mut self.2 {
            if u.dispatch(None) {
                memory_barrier(self.0);
            }
            u.flush(self.0);
        }
        let s = |(a, b, c): (u32, u32, u32)| Size([a as usize, b as usize, c as usize]);
        let f = msg!(unsafe extern "C" fn(Id, Sel, Size, Size));
        // SAFETY: live encoder with a pipeline set by the caller (Metal validates the
        // threadgroup size against it in debug layers only; callers stay within
        // `max_threads`).
        unsafe {
            f(
                self.0,
                sel!("dispatchThreadgroups:threadsPerThreadgroup:"),
                s(groups),
                s(threads),
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use crate::{Device, PixelFormat, Pool, TextureType, TextureUsage};

    /// A kernel writes a buffer through a read-write texture buffer, a second (indirect)
    /// dispatch in the same encoder reads it back: serial dispatches see each other's
    /// writes, and texture buffers alias their buffer's bytes.
    #[test]
    fn texture_buffer_views_and_ordered_indirect_dispatches() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev
            .compile(
                "#include <metal_stdlib>\nusing namespace metal;\n\
                 kernel void a(texture_buffer<uint, access::read_write> t [[texture(0)]],\n\
                 uint i [[thread_position_in_grid]]) { t.write(uint4(i * 3u + 7u), i); }\n\
                 kernel void b(texture_buffer<uint> t [[texture(0)]], device uint *o [[buffer(0)]],\n\
                 uint i [[thread_position_in_grid]]) { o[i] = t.read(i).x + 1u; }\n",
            )
            .unwrap();
        let pa = dev
            .new_compute_pipeline(&lib.function("a").unwrap())
            .unwrap();
        let pb = dev
            .new_compute_pipeline(&lib.function("b").unwrap())
            .unwrap();
        let align = dev.texture_buffer_alignment(PixelFormat::R32Uint);
        assert!(align.is_power_of_two() && align <= 256, "alignment {align}");
        const N: u32 = 1 << 16;
        let buf = dev.new_buffer(align + N as usize * 4).unwrap();
        let usage = TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE;
        let tb = buf
            .texture_view(&dev, PixelFormat::R32Uint, align, N, usage)
            .unwrap();
        assert_eq!(
            (tb.texture_type(), tb.width(), tb.format()),
            (TextureType::TextureBuffer, N, PixelFormat::R32Uint)
        );
        assert!(
            tb.view(PixelFormat::R32Uint, TextureType::D2, 0..1, 0..1)
                .is_err()
        );
        // checked instead of raising
        let r32 = PixelFormat::R32Uint;
        assert!(buf.texture_view(&dev, r32, align, N + 1, usage).is_err());
        assert!(buf.texture_view(&dev, r32, 0, 0, usage).is_err());
        assert!(
            buf.texture_view(&dev, PixelFormat::Depth32Float, 0, 1, usage)
                .is_err()
        );
        if align > 1 {
            assert!(buf.texture_view(&dev, r32, 1, 1, usage).is_err());
        }
        // a row that is not a multiple of the alignment, ending at the buffer's end
        let small = dev.new_buffer(20).unwrap();
        assert_eq!(
            small.texture_view(&dev, r32, 0, 5, usage).unwrap().width(),
            5
        );
        let rgba = PixelFormat::Rgba32Uint;
        assert!(small.texture_view(&dev, rgba, 16, 1, usage).is_err());
        let out = dev.new_buffer(N as usize * 4).unwrap();
        let args: Vec<u8> = [N / 64, 1, 1]
            .iter()
            .flat_map(|v: &u32| v.to_le_bytes())
            .collect();
        let args = dev.new_buffer_with_bytes(&args).unwrap();
        let mut cb = queue.command_buffer();
        let e = cb.compute();
        e.set_pipeline(&pa);
        e.set_texture(0, &tb);
        e.dispatch((N / 64, 1, 1), (64, 1, 1));
        e.set_pipeline(&pb);
        e.set_buffer(0, &out, 0).unwrap();
        e.dispatch_indirect(&args, 0, (64, 1, 1)).unwrap();
        assert!(e.dispatch_indirect(&args, 4, (64, 1, 1)).is_err());
        assert!(e.dispatch_indirect(&args, 2, (64, 1, 1)).is_err());
        assert!(cb.in_compute());
        cb.commit();
        cb.wait().unwrap();
        let mut got = vec![0u8; N as usize * 4];
        out.read(0, &mut got).unwrap();
        let mut raw = vec![0u8; N as usize * 4];
        buf.read(align, &mut raw).unwrap();
        for i in 0..N as usize {
            let w = |b: &[u8]| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!(w(&raw), i as u32 * 3 + 7, "buffer word {i}");
            assert_eq!(w(&got), i as u32 * 3 + 8, "read after write, word {i}");
        }
        eprintln!("texture buffer alignment (R32Uint): {align} bytes");
    }

    /// A kernel runs over a buffer in order with the blits around it.
    #[test]
    fn compute_kernel_rewrites_a_buffer_between_blits() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let queue = dev.new_queue().unwrap();
        let lib = dev
            .compile(
                "#include <metal_stdlib>\nusing namespace metal;\n\
                 kernel void k(device uint *b [[buffer(0)]], constant uint &n [[buffer(1)]],\n\
                 uint i [[thread_position_in_grid]]) { if (i < n) b[i] = b[i] * 2u + 1u; }\n",
            )
            .unwrap();
        let p = dev
            .new_compute_pipeline(&lib.function("k").unwrap())
            .unwrap();
        assert!(p.max_threads() >= 64 && p.thread_width() >= 1);
        let src: Vec<u8> = (0..100u32).flat_map(|v| v.to_le_bytes()).collect();
        let a = dev.new_buffer_with_bytes(&src).unwrap();
        let b = dev.new_buffer(400).unwrap();
        let mut cb = queue.command_buffer();
        cb.blit().copy_buffer(&a, 0, &b, 0, 400).unwrap();
        let e = cb.compute();
        e.set_pipeline(&p);
        e.set_buffer(0, &b, 8).unwrap(); // skip the first two values
        e.set_bytes(1, &98u32.to_le_bytes()).unwrap();
        e.dispatch((4, 1, 1), (32, 1, 1)); // 128 threads, 98 in range
        assert!(e.set_buffer(0, &b, 400).is_err());
        cb.blit().copy_buffer(&b, 0, &a, 0, 400).unwrap();
        cb.commit();
        cb.wait().unwrap();
        let mut out = [0u8; 400];
        a.read(0, &mut out).unwrap();
        let v: Vec<u32> = out
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        assert_eq!(&v[..2], &[0, 1], "before the bound range");
        for (i, &x) in v.iter().enumerate().skip(2) {
            assert_eq!(x, i as u32 * 2 + 1, "value {i}");
        }
    }
}
