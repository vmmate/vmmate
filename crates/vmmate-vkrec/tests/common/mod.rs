// SPDX-License-Identifier: LGPL-2.1-or-later
//! Test doubles: the glue's allocator, a fake Wine (its unix call and the replay entry), the app's
//! memory, and an oracle hash of each call's arguments computed from hand-written mirrors of the
//! Vulkan structs (Vulkan 1.4 spec), not from the generated descriptors.
#![allow(
    dead_code,
    non_snake_case,
    reason = "shared by several test binaries; Vulkan's field names"
)]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use vmmate_vkrec::arena::Alloc;
use vmmate_vkrec::cmds::{NAMES, UNIX_COUNT};
use vmmate_vkrec::rec::{Host, Mode, Recorder};
use vmmate_vkrec::replay::{self, OP_REPLAY, OP_STATS, ReplayParams, tail_ok, tail_runs};

unsafe extern "C" {
    fn malloc(n: usize) -> *mut c_void;
    fn free(p: *mut c_void);
}

pub type Reenter = Box<dyn Fn(u32)>;

thread_local! {
    pub static ALLOCS: Cell<i64> = const { Cell::new(0) };
    pub static FAIL_ALLOC_AFTER: Cell<i64> = const { Cell::new(-1) };
    pub static LOG: RefCell<Vec<(u32, u64)>> = const { RefCell::new(Vec::new()) };
    pub static TRANSITIONS: Cell<u64> = const { Cell::new(0) };
    pub static STATS_PUSHED: RefCell<Vec<[u64; 6]>> = const { RefCell::new(Vec::new()) };
    pub static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    pub static NOW: Cell<u64> = const { Cell::new(0) };
    /// Called from inside a replayed record (a debug callback re-entering winevulkan).
    pub static REENTER: RefCell<Option<Reenter>> = const { RefCell::new(None) };
    pub static BAD: Cell<u32> = const { Cell::new(0) };
    /// The next replay reports a bad record after its walk (as if the app scribbled on the arena).
    pub static FORCE_BAD: Cell<bool> = const { Cell::new(false) };
}

pub unsafe extern "C" fn t_alloc(n: usize) -> *mut c_void {
    let left = FAIL_ALLOC_AFTER.get();
    if left == 0 {
        return std::ptr::null_mut();
    }
    if left > 0 {
        FAIL_ALLOC_AFTER.set(left - 1);
    }
    ALLOCS.set(ALLOCS.get() + 1);
    // SAFETY: libc malloc.
    unsafe { malloc(n) }
}

pub unsafe extern "C" fn t_free(p: *mut c_void) {
    if !p.is_null() {
        ALLOCS.set(ALLOCS.get() - 1);
    }
    // SAFETY: from t_alloc.
    unsafe { free(p) }
}

pub fn alloc() -> Alloc {
    Alloc {
        alloc: t_alloc,
        free: t_free,
    }
}

unsafe extern "C" fn t_log(s: *const std::ffi::c_char) {
    // SAFETY: NUL-terminated.
    let s = unsafe { std::ffi::CStr::from_ptr(s) }
        .to_string_lossy()
        .into_owned();
    LINES.with(|l| l.borrow_mut().push(s));
}

unsafe extern "C" fn t_now() -> u64 {
    NOW.get()
}

/// Wine's PE command buffer, as far as the recorder cares: some fields, then the glue's pointer.
#[repr(C)]
pub struct FakeCb {
    pub obj: [u64; 3],
    pub pool_link: [u64; 2],
    pub vkrec: *mut c_void,
}

impl FakeCb {
    pub fn new() -> Box<FakeCb> {
        Box::new(FakeCb {
            obj: [0x5eed; 3],
            pool_link: [0; 2],
            vkrec: std::ptr::null_mut(),
        })
    }
}

/// Wine's PE command pool: its object, then the list of its buffers' pool_link fields.
#[repr(C)]
pub struct FakePool {
    pub obj: [u64; 3],
    pub command_buffers: [*mut c_void; 2],
}

impl FakePool {
    /// A pool whose list holds cbs, in order (Wine's circular struct list).
    pub fn with(cbs: &mut [&mut FakeCb]) -> Box<FakePool> {
        let mut p = Box::new(FakePool {
            obj: [0x9001; 3],
            command_buffers: [std::ptr::null_mut(); 2],
        });
        let head: *mut c_void = (&raw mut p.command_buffers).cast();
        let links: Vec<*mut c_void> = cbs
            .iter_mut()
            .map(|c| (&raw mut c.pool_link).cast())
            .collect();
        let n = links.len();
        for (i, &l) in links.iter().enumerate() {
            let next = if i + 1 < n { links[i + 1] } else { head };
            let prev = if i > 0 { links[i - 1] } else { head };
            // SAFETY: each link is a FakeCb's [next, prev] pair.
            unsafe { l.cast::<[*mut c_void; 2]>().write([next, prev]) };
        }
        p.command_buffers = if n == 0 {
            [head, head]
        } else {
            [links[0], links[n - 1]]
        };
        p
    }
}

pub fn host() -> Host {
    Host {
        alloc: alloc(),
        unix_call: fake_unix_call,
        log: Some(t_log),
        now_ms: Some(t_now),
        state_off: std::mem::offset_of!(FakeCb, vkrec),
        pool_list_off: std::mem::offset_of!(FakePool, command_buffers),
        pool_link_off: std::mem::offset_of!(FakeCb, pool_link),
        replay_id: UNIX_COUNT as u32,
    }
}

pub fn recorder(mode: Mode) -> Recorder {
    Recorder::new(host(), mode, false)
}

pub fn id(name: &str) -> u32 {
    NAMES
        .iter()
        .position(|n| *n == name)
        .unwrap_or_else(|| panic!("{name}")) as u32
}

/// Wine's __wine_unix_call for the test: the replay entry runs the unix side's walk; every other id is
/// a thunk that logs (id, oracle hash).
pub unsafe extern "C" fn fake_unix_call(code: u32, params: *mut c_void) -> u32 {
    TRANSITIONS.set(TRANSITIONS.get() + 1);
    if code as usize == UNIX_COUNT {
        // SAFETY: the recorder's own params.
        let p = unsafe { &mut *params.cast::<ReplayParams>() };
        if p.op == OP_STATS {
            STATS_PUSHED.with(|s| s.borrow_mut().push(p.stats));
            return 0;
        }
        assert_eq!(p.op, OP_REPLAY);
        // SAFETY: the recorder's chunk list.
        match unsafe {
            replay::run(p.head as *const _, |id, a| {
                thunk(id, a.cast());
            })
        } {
            Ok(n) => p.replayed = n,
            Err((n, b)) => {
                p.replayed = n;
                p.bad = 1 + b as u32;
                BAD.set(BAD.get() + 1);
            }
        }
        if FORCE_BAD.replace(false) {
            p.bad = 2;
        }
        if !tail_runs(p.tail_id, p.bad) {
            return 0;
        }
        assert!(tail_ok(p.tail_id), "tail {}", NAMES[p.tail_id as usize]);
        return thunk(p.tail_id, p.tail_params as *mut c_void);
    }
    thunk(code, params)
}

/// One of Wine's unix thunks: reads its arguments (here: hashes them) and logs.
pub fn thunk(id: u32, params: *mut c_void) -> u32 {
    // SAFETY: params is id's params struct, built by a test as Wine's PE thunk would.
    let h = unsafe { oracle(NAMES[id as usize], params.cast()) };
    LOG.with(|l| l.borrow_mut().push((id, h)));
    if let Some(f) = REENTER.with(|r| r.borrow_mut().take()) {
        f(id);
    }
    0
}

/// FNV-1a over what a driver would read; pointers count only as null or not.
#[derive(Default)]
pub struct H(u64);

impl H {
    fn bytes(&mut self, b: &[u8]) {
        if self.0 == 0 {
            self.0 = 0xcbf29ce484222325;
        }
        for &x in b {
            self.0 ^= x as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes())
    }
    fn null(&mut self, p: *const c_void) {
        self.u32(p.is_null() as u32)
    }
    /// n elements of size bytes at p (nothing when p is null or n is 0).
    unsafe fn arr<T>(&mut self, p: *const T, n: usize) {
        self.null(p.cast());
        if !p.is_null() && n != 0 {
            // SAFETY: caller.
            self.bytes(unsafe {
                std::slice::from_raw_parts(p.cast::<u8>(), n * std::mem::size_of::<T>())
            });
        }
    }
}

// Vulkan 1.4 structs used by the equivalence tests (hand-written from the spec).
pub const ST_MEMORY_BARRIER_2: u32 = 1000314000;
pub const ST_BUFFER_MEMORY_BARRIER_2: u32 = 1000314001;
pub const ST_IMAGE_MEMORY_BARRIER_2: u32 = 1000314002;
pub const ST_DEPENDENCY_INFO: u32 = 1000314003;
pub const ST_SAMPLE_LOCATIONS_INFO_EXT: u32 = 1000143000;
pub const ST_RENDERING_INFO: u32 = 1000044000;
pub const ST_RENDERING_ATTACHMENT_INFO: u32 = 1000044001;
pub const ST_DEVICE_GROUP_RENDER_PASS_BEGIN_INFO: u32 = 1000060003;
pub const ST_RENDER_PASS_BEGIN_INFO: u32 = 43;
pub const ST_DEBUG_UTILS_LABEL_EXT: u32 = 1000128002;
pub const ST_COMMAND_BUFFER_BEGIN_INFO: u32 = 42;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkImageSubresourceLayers {
    pub aspectMask: u32,
    pub mipLevel: u32,
    pub baseArrayLayer: u32,
    pub layerCount: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkBufferImageCopy {
    pub bufferOffset: u64,
    pub bufferRowLength: u32,
    pub bufferImageHeight: u32,
    pub imageSubresource: VkImageSubresourceLayers,
    pub imageOffset: [i32; 3],
    pub imageExtent: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkMemoryBarrier2 {
    pub sType: u32,
    pub pNext: *const c_void,
    pub srcStageMask: u64,
    pub srcAccessMask: u64,
    pub dstStageMask: u64,
    pub dstAccessMask: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkBufferMemoryBarrier2 {
    pub sType: u32,
    pub pNext: *const c_void,
    pub srcStageMask: u64,
    pub srcAccessMask: u64,
    pub dstStageMask: u64,
    pub dstAccessMask: u64,
    pub srcQueueFamilyIndex: u32,
    pub dstQueueFamilyIndex: u32,
    pub buffer: u64,
    pub offset: u64,
    pub size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkImageMemoryBarrier2 {
    pub sType: u32,
    pub pNext: *const c_void,
    pub srcStageMask: u64,
    pub srcAccessMask: u64,
    pub dstStageMask: u64,
    pub dstAccessMask: u64,
    pub oldLayout: u32,
    pub newLayout: u32,
    pub srcQueueFamilyIndex: u32,
    pub dstQueueFamilyIndex: u32,
    pub image: u64,
    pub subresourceRange: [u32; 5],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkDependencyInfo {
    pub sType: u32,
    pub pNext: *const c_void,
    pub dependencyFlags: u32,
    pub memoryBarrierCount: u32,
    pub pMemoryBarriers: *const VkMemoryBarrier2,
    pub bufferMemoryBarrierCount: u32,
    pub pBufferMemoryBarriers: *const VkBufferMemoryBarrier2,
    pub imageMemoryBarrierCount: u32,
    pub pImageMemoryBarriers: *const VkImageMemoryBarrier2,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkSampleLocationEXT {
    pub x: f32,
    pub y: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkSampleLocationsInfoEXT {
    pub sType: u32,
    pub pNext: *const c_void,
    pub sampleLocationsPerPixel: u32,
    pub sampleLocationGridSize: [u32; 2],
    pub sampleLocationsCount: u32,
    pub pSampleLocations: *const VkSampleLocationEXT,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkRect2D {
    pub offset: [i32; 2],
    pub extent: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkRenderingAttachmentInfo {
    pub sType: u32,
    pub pNext: *const c_void,
    pub imageView: u64,
    pub imageLayout: u32,
    pub resolveMode: u32,
    pub resolveImageView: u64,
    pub resolveImageLayout: u32,
    pub loadOp: u32,
    pub storeOp: u32,
    pub clearValue: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkRenderingInfo {
    pub sType: u32,
    pub pNext: *const c_void,
    pub flags: u32,
    pub renderArea: VkRect2D,
    pub layerCount: u32,
    pub viewMask: u32,
    pub colorAttachmentCount: u32,
    pub pColorAttachments: *const VkRenderingAttachmentInfo,
    pub pDepthAttachment: *const VkRenderingAttachmentInfo,
    pub pStencilAttachment: *const VkRenderingAttachmentInfo,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkDeviceGroupRenderPassBeginInfo {
    pub sType: u32,
    pub pNext: *const c_void,
    pub deviceMask: u32,
    pub deviceRenderAreaCount: u32,
    pub pDeviceRenderAreas: *const VkRect2D,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkRenderPassBeginInfo {
    pub sType: u32,
    pub pNext: *const c_void,
    pub renderPass: u64,
    pub framebuffer: u64,
    pub renderArea: VkRect2D,
    pub clearValueCount: u32,
    pub pClearValues: *const [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkDebugUtilsLabelEXT {
    pub sType: u32,
    pub pNext: *const c_void,
    pub pLabelName: *const u8,
    pub color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkViewport {
    pub v: [f32; 6],
}

// Wine's params structs (loader_thunks.h) of the commands the tests issue.
#[repr(C)]
pub struct PPreprocess {
    pub cb: *mut FakeCb,
    pub pGeneratedCommandsInfo: *const c_void,
    pub stateCommandBuffer: *mut FakeCb,
}
#[repr(C)]
pub struct PResetPool {
    pub device: u64,
    pub commandPool: *mut FakePool,
    pub flags: u32,
    pub result: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PDraw {
    pub cb: *mut FakeCb,
    pub vertexCount: u32,
    pub instanceCount: u32,
    pub firstVertex: u32,
    pub firstInstance: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PCopyBufferToImage {
    pub cb: *mut FakeCb,
    pub srcBuffer: u64,
    pub dstImage: u64,
    pub dstImageLayout: u32,
    pub regionCount: u32,
    pub pRegions: *const VkBufferImageCopy,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PPipelineBarrier2 {
    pub cb: *mut FakeCb,
    pub pDependencyInfo: *const VkDependencyInfo,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PPushConstants {
    pub cb: *mut FakeCb,
    pub layout: u64,
    pub stageFlags: u32,
    pub offset: u32,
    pub size: u32,
    pub pValues: *const u8,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PUpdateBuffer {
    pub cb: *mut FakeCb,
    pub dstBuffer: u64,
    pub dstOffset: u64,
    pub dataSize: u64,
    pub pData: *const u8,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PBeginRendering {
    pub cb: *mut FakeCb,
    pub pRenderingInfo: *const VkRenderingInfo,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PBeginRenderPass {
    pub cb: *mut FakeCb,
    pub pRenderPassBegin: *const VkRenderPassBeginInfo,
    pub contents: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PBindVertexBuffers2 {
    pub cb: *mut FakeCb,
    pub firstBinding: u32,
    pub bindingCount: u32,
    pub pBuffers: *const u64,
    pub pOffsets: *const u64,
    pub pSizes: *const u64,
    pub pStrides: *const u64,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PSetViewport {
    pub cb: *mut FakeCb,
    pub firstViewport: u32,
    pub viewportCount: u32,
    pub pViewports: *const VkViewport,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PSetBlendConstants {
    pub cb: *mut FakeCb,
    pub blendConstants: *const f32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PDebugLabel {
    pub cb: *mut FakeCb,
    pub pLabelInfo: *const VkDebugUtilsLabelEXT,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PExecuteCommands {
    pub cb: *mut FakeCb,
    pub commandBufferCount: u32,
    pub pCommandBuffers: *const u64,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PBegin {
    pub cb: *mut FakeCb,
    pub pBeginInfo: *const c_void,
    pub result: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PEnd {
    pub cb: *mut FakeCb,
    pub result: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PReset {
    pub cb: *mut FakeCb,
    pub flags: u32,
    pub result: i32,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PFree {
    pub device: u64,
    pub commandPool: u64,
    pub commandBufferCount: u32,
    pub pCommandBuffers: *const *mut FakeCb,
}

unsafe fn chain(h: &mut H, mut p: *const c_void) {
    while !p.is_null() {
        // SAFETY: a chain member (oracle callers).
        let st = unsafe { p.cast::<u32>().read() };
        h.u32(st);
        // SAFETY: as above, by sType.
        unsafe {
            match st {
                ST_SAMPLE_LOCATIONS_INFO_EXT => {
                    let s = &*p.cast::<VkSampleLocationsInfoEXT>();
                    h.u32(s.sampleLocationsPerPixel);
                    h.bytes(&[
                        s.sampleLocationGridSize[0] as u8,
                        s.sampleLocationGridSize[1] as u8,
                    ]);
                    h.u32(s.sampleLocationsCount);
                    h.arr(s.pSampleLocations, s.sampleLocationsCount as usize);
                    p = s.pNext;
                }
                ST_DEVICE_GROUP_RENDER_PASS_BEGIN_INFO => {
                    let s = &*p.cast::<VkDeviceGroupRenderPassBeginInfo>();
                    h.u32(s.deviceMask);
                    h.u32(s.deviceRenderAreaCount);
                    h.arr(s.pDeviceRenderAreas, s.deviceRenderAreaCount as usize);
                    p = s.pNext;
                }
                ST_RENDER_PASS_SAMPLE_LOCATIONS_BEGIN_INFO_EXT => {
                    let s = &*p.cast::<VkRenderPassSampleLocationsBeginInfoEXT>();
                    attachment_samples(
                        h,
                        s.pAttachmentInitialSampleLocations,
                        s.attachmentInitialSampleLocationsCount,
                    );
                    attachment_samples(
                        h,
                        s.pPostSubpassSampleLocations,
                        s.postSubpassSampleLocationsCount,
                    );
                    p = s.pNext;
                }
                // a member the oracle does not know: the driver would skip it
                _ => return,
            }
        }
    }
}

unsafe fn attachment(h: &mut H, a: *const VkRenderingAttachmentInfo) {
    h.null(a.cast());
    if a.is_null() {
        return;
    }
    // SAFETY: valid (caller).
    let a = unsafe { &*a };
    h.u32(a.sType);
    h.u64(a.imageView);
    h.u32(a.imageLayout);
    h.u32(a.resolveMode);
    h.u64(a.resolveImageView);
    h.u32(a.resolveImageLayout);
    h.u32(a.loadOp);
    h.u32(a.storeOp);
    for v in a.clearValue {
        h.u32(v);
    }
    // SAFETY: as above.
    unsafe { chain(h, a.pNext) };
}

/// What the driver reads for one call (the arguments' values and pointees, never pointer values).
///
/// # Safety
/// p is name's params struct, as built by the tests.
pub unsafe fn oracle(name: &str, p: *const u8) -> u64 {
    let mut h = H::default();
    h.bytes(name.as_bytes());
    // SAFETY: by name, the params struct and its pointees are valid (caller).
    unsafe {
        match name {
            "vkCmdDraw" => {
                let p = &*p.cast::<PDraw>();
                for v in [
                    p.vertexCount,
                    p.instanceCount,
                    p.firstVertex,
                    p.firstInstance,
                ] {
                    h.u32(v);
                }
            }
            "vkCmdCopyBufferToImage" => {
                let p = &*p.cast::<PCopyBufferToImage>();
                h.u64(p.srcBuffer);
                h.u64(p.dstImage);
                h.u32(p.dstImageLayout);
                h.u32(p.regionCount);
                h.arr(p.pRegions, p.regionCount as usize);
            }
            "vkCmdPipelineBarrier2" => {
                let d = &*(*p.cast::<PPipelineBarrier2>()).pDependencyInfo;
                h.u32(d.sType);
                chain(&mut h, d.pNext);
                h.u32(d.dependencyFlags);
                h.u32(d.memoryBarrierCount);
                for k in 0..d.memoryBarrierCount as usize {
                    let b = &*d.pMemoryBarriers.add(k);
                    h.u32(b.sType);
                    for v in [
                        b.srcStageMask,
                        b.srcAccessMask,
                        b.dstStageMask,
                        b.dstAccessMask,
                    ] {
                        h.u64(v);
                    }
                    chain(&mut h, b.pNext);
                }
                h.u32(d.bufferMemoryBarrierCount);
                for k in 0..d.bufferMemoryBarrierCount as usize {
                    let b = &*d.pBufferMemoryBarriers.add(k);
                    h.u32(b.sType);
                    for v in [
                        b.srcStageMask,
                        b.srcAccessMask,
                        b.dstStageMask,
                        b.dstAccessMask,
                        b.buffer,
                        b.offset,
                        b.size,
                    ] {
                        h.u64(v);
                    }
                    h.u32(b.srcQueueFamilyIndex);
                    h.u32(b.dstQueueFamilyIndex);
                    chain(&mut h, b.pNext);
                }
                h.u32(d.imageMemoryBarrierCount);
                for k in 0..d.imageMemoryBarrierCount as usize {
                    let b = &*d.pImageMemoryBarriers.add(k);
                    h.u32(b.sType);
                    for v in [
                        b.srcStageMask,
                        b.srcAccessMask,
                        b.dstStageMask,
                        b.dstAccessMask,
                        b.image,
                    ] {
                        h.u64(v);
                    }
                    for v in [
                        b.oldLayout,
                        b.newLayout,
                        b.srcQueueFamilyIndex,
                        b.dstQueueFamilyIndex,
                    ] {
                        h.u32(v);
                    }
                    for v in b.subresourceRange {
                        h.u32(v);
                    }
                    chain(&mut h, b.pNext);
                }
            }
            "vkCmdPushConstants" => {
                let p = &*p.cast::<PPushConstants>();
                h.u64(p.layout);
                h.u32(p.stageFlags);
                h.u32(p.offset);
                h.u32(p.size);
                h.arr(p.pValues, p.size as usize);
            }
            "vkCmdUpdateBuffer" => {
                let p = &*p.cast::<PUpdateBuffer>();
                h.u64(p.dstBuffer);
                h.u64(p.dstOffset);
                h.u64(p.dataSize);
                h.arr(p.pData, p.dataSize as usize);
            }
            "vkCmdBeginRendering" => {
                let r = &*(*p.cast::<PBeginRendering>()).pRenderingInfo;
                h.u32(r.sType);
                h.u32(r.flags);
                h.bytes(std::slice::from_raw_parts(
                    (&raw const r.renderArea).cast::<u8>(),
                    16,
                ));
                h.u32(r.layerCount);
                h.u32(r.viewMask);
                h.u32(r.colorAttachmentCount);
                h.null(r.pColorAttachments.cast());
                for k in 0..r.colorAttachmentCount as usize {
                    attachment(&mut h, r.pColorAttachments.add(k));
                }
                attachment(&mut h, r.pDepthAttachment);
                attachment(&mut h, r.pStencilAttachment);
                chain(&mut h, r.pNext);
            }
            "vkCmdBeginRenderPass" => {
                let p = &*p.cast::<PBeginRenderPass>();
                let r = &*p.pRenderPassBegin;
                h.u32(p.contents);
                h.u32(r.sType);
                h.u64(r.renderPass);
                h.u64(r.framebuffer);
                h.bytes(std::slice::from_raw_parts(
                    (&raw const r.renderArea).cast::<u8>(),
                    16,
                ));
                h.u32(r.clearValueCount);
                h.arr(r.pClearValues, r.clearValueCount as usize);
                chain(&mut h, r.pNext);
            }
            "vkCmdBindVertexBuffers2" => {
                let p = &*p.cast::<PBindVertexBuffers2>();
                let n = p.bindingCount as usize;
                h.u32(p.firstBinding);
                h.u32(p.bindingCount);
                h.arr(p.pBuffers, n);
                h.arr(p.pOffsets, n);
                h.arr(p.pSizes, n);
                h.arr(p.pStrides, n);
            }
            "vkCmdSetViewport" => {
                let p = &*p.cast::<PSetViewport>();
                h.u32(p.firstViewport);
                h.u32(p.viewportCount);
                h.arr(p.pViewports, p.viewportCount as usize);
            }
            "vkCmdSetBlendConstants" => {
                h.arr((*p.cast::<PSetBlendConstants>()).blendConstants, 4);
            }
            "vkCmdBeginDebugUtilsLabelEXT" | "vkCmdInsertDebugUtilsLabelEXT" => {
                let l = &*(*p.cast::<PDebugLabel>()).pLabelInfo;
                h.u32(l.sType);
                h.bytes(std::ffi::CStr::from_ptr(l.pLabelName.cast()).to_bytes());
                for c in l.color {
                    h.u32(c.to_bits());
                }
            }
            "vkCmdEndDebugUtilsLabelEXT" => {}
            "vkCmdExecuteCommands" => {
                let p = &*p.cast::<PExecuteCommands>();
                h.u32(p.commandBufferCount);
                h.arr(p.pCommandBuffers, p.commandBufferCount as usize);
            }
            "vkBeginCommandBuffer" => {
                (*p.cast_mut().cast::<PBegin>()).result = 0;
            }
            "vkEndCommandBuffer" => {
                (*p.cast_mut().cast::<PEnd>()).result = 0;
            }
            "vkResetCommandBuffer" => {
                (*p.cast_mut().cast::<PReset>()).result = 0;
            }
            "vkFreeCommandBuffers" | "vkQueuePresentKHR" | "vkResetCommandPool" => {}
            "vkCmdPreprocessGeneratedCommandsEXT" => {
                h.u64((*p.cast::<PPreprocess>()).stateCommandBuffer as u64);
            }
            other => panic!("oracle: no mirror for {other}"),
        }
    }
    h.0
}

/// The app's memory for one call: params and pointees in one buffer the test scribbles over once the
/// call returns (a recorder that kept a pointer into it would replay garbage).
pub struct App {
    mem: Vec<u64>,
    at: usize,
}

impl App {
    pub fn new() -> App {
        App {
            mem: vec![0; 4096],
            at: 0,
        }
    }

    pub fn put<T: Copy>(&mut self, v: T) -> *mut T {
        self.slice(&[v])
    }

    pub fn slice<T: Copy>(&mut self, v: &[T]) -> *mut T {
        let bytes = std::mem::size_of_val(v);
        let words = bytes.div_ceil(8).max(1);
        assert!(self.at + words <= self.mem.len(), "test app memory full");
        let p = self.mem[self.at..].as_mut_ptr().cast::<T>();
        // SAFETY: room checked; u64 storage is aligned for every Vulkan type.
        unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), p, v.len()) };
        self.at += words;
        p
    }

    pub fn cstr(&mut self, s: &str) -> *const u8 {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        self.slice(&b)
    }

    pub fn scribble(&mut self) {
        self.mem.fill(0xABAB_ABAB_ABAB_ABAB);
    }
}

/// Issues one call through the recorder as winevulkan's PE thunk would.
pub fn issue<P>(rec: &Recorder, name: &str, p: *mut P) -> u32 {
    // SAFETY: p is name's params struct.
    unsafe { rec.call(id(name), p.cast()) }
}

pub fn take_log() -> Vec<(u32, u64)> {
    LOG.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

pub fn reset_thread() {
    take_log();
    TRANSITIONS.set(0);
    BAD.set(0);
    LINES.with(|l| l.borrow_mut().clear());
    STATS_PUSHED.with(|s| s.borrow_mut().clear());
    FAIL_ALLOC_AFTER.set(-1);
    REENTER.with(|r| *r.borrow_mut() = None);
}

pub fn begin(rec: &Recorder, cb: &mut FakeCb) -> u32 {
    let mut p = PBegin {
        cb,
        pBeginInfo: std::ptr::null(),
        result: -1,
    };
    issue(rec, "vkBeginCommandBuffer", &mut p)
}

pub fn end(rec: &Recorder, cb: &mut FakeCb) -> (u32, i32) {
    let mut p = PEnd { cb, result: -1 };
    let s = issue(rec, "vkEndCommandBuffer", &mut p);
    (s, p.result)
}

pub fn free_cbs(rec: &Recorder, cbs: &[*mut FakeCb]) {
    let mut p = PFree {
        device: 1,
        commandPool: 2,
        commandBufferCount: cbs.len() as u32,
        pCommandBuffers: cbs.as_ptr(),
    };
    issue(rec, "vkFreeCommandBuffers", &mut p);
}

pub fn mode_name(m: Mode) -> &'static str {
    match m {
        Mode::Off => "off",
        Mode::Count => "count",
        Mode::Batch => "batch",
    }
}

pub const ST_RENDER_PASS_SAMPLE_LOCATIONS_BEGIN_INFO_EXT: u32 = 1000143001;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkAttachmentSampleLocationsEXT {
    pub index: u32,
    pub sampleLocationsInfo: VkSampleLocationsInfoEXT,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VkRenderPassSampleLocationsBeginInfoEXT {
    pub sType: u32,
    pub pNext: *const c_void,
    pub attachmentInitialSampleLocationsCount: u32,
    pub pAttachmentInitialSampleLocations: *const VkAttachmentSampleLocationsEXT,
    pub postSubpassSampleLocationsCount: u32,
    pub pPostSubpassSampleLocations: *const VkAttachmentSampleLocationsEXT,
}

unsafe fn sample_info(h: &mut H, s: &VkSampleLocationsInfoEXT) {
    h.u32(s.sType);
    h.u32(s.sampleLocationsPerPixel);
    h.bytes(&[
        s.sampleLocationGridSize[0] as u8,
        s.sampleLocationGridSize[1] as u8,
    ]);
    h.u32(s.sampleLocationsCount);
    // SAFETY: caller.
    unsafe {
        h.arr(s.pSampleLocations, s.sampleLocationsCount as usize);
        chain(h, s.pNext);
    }
}

unsafe fn attachment_samples(h: &mut H, p: *const VkAttachmentSampleLocationsEXT, n: u32) {
    h.u32(n);
    h.null(p.cast());
    for k in 0..n as usize {
        // SAFETY: caller.
        unsafe {
            let a = &*p.add(k);
            h.u32(a.index);
            sample_info(h, &a.sampleLocationsInfo);
        }
    }
}
