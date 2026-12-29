//! Executor Metal tests for the zero-copy dynamic constant-buffer ring.
//!
//! 1. Out-of-range CB reads past `Cmd::SetConstantBuffer { size }` inside a dense
//!    `Ext::BufferMemory` slab return exact zeros (never the neighbouring slice's canary
//!    bytes), for both `<= 4 KiB` (`setBytes`) and `> 4 KiB` (`Transient::upload_padded`).
//! 2. Two draws in the same pass reading two discarded slices `(slab, 0, 16)` and
//!    `(slab, 256, 16)` render their distinct colors cleanly.
//! 3. `WRITE_NO_OVERWRITE` mutating a short `Ext::BufferMemory` slice in place between two
//!    draws (without re-sending `SetConstantBuffer`) refreshes the executor's padded copy
//!    while still returning zeros past `size`.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const SLAB: u32 = 80;
const PS_PAIR_32: u32 = 81;
const PS_PAIR_4800: u32 = 82;

const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];

const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

fn half(x: f32) -> [Viewport; 1] {
    [Viewport {
        x,
        y: 0.0,
        width: 8.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }]
}

/// ps_4_0 declaring `cb0[vec4s]`: `o0 = cb0[0] + cb0[tail_idx]`.
fn ps_cb0_plus_tail(vec4s: u32, tail_idx: u32) -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, vec4s,
        0x0900_0000, 0x0010_20f2, 0, 0x0020_8e46, 0, 0, 0x0020_8e46, 0, tail_idx,
        0x0100_003e,
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (b"SHDR", prog),
    ])
}

/// Page-aligned (`BUFFER_MEMORY_ALIGN` = 16 KiB) shared memory owned for the test's life.
struct PageBuf {
    ptr: *mut u8,
    len: usize,
}

impl PageBuf {
    fn new(len: usize) -> Self {
        let align = BUFFER_MEMORY_ALIGN as usize;
        let len = len.next_multiple_of(align);
        let layout = std::alloc::Layout::from_size_align(len, align).unwrap();
        // SAFETY: nonzero page-aligned layout.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        Self { ptr, len }
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= self.len);
        // SAFETY: disjoint non-overlapping copy within owned allocation.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(offset), bytes.len()) };
    }

    fn addr(&self) -> u64 {
        self.ptr as u64
    }
}

impl Drop for PageBuf {
    fn drop(&mut self) {
        let align = BUFFER_MEMORY_ALIGN as usize;
        let layout = std::alloc::Layout::from_size_align(self.len, align).unwrap();
        // SAFETY: allocated by `PageBuf::new` with the same layout.
        unsafe { std::alloc::dealloc(self.ptr, layout) };
    }
}

/// (G1) Binding a 16-byte slice `(SLAB, offset=0, size=16)` inside a 16 KiB dense slab
/// packed with non-zero canary bytes right after byte 16 MUST read exact zeros at
/// `cb0[1]` (32 B shader, `<= 4 KiB`) and at `cb0[299]` (4800 B shader, `> 4 KiB` ring path).
#[test]
fn short_cb_slice_in_dense_slab_reads_zeros_past_size() {
    vmmate_gpulock::gpu_test_guard!();
    let mut slab = PageBuf::new(16 << 10);
    // Slice 0 [0..16): pure GREEN (0, 1, 0, 1).
    slab.write(0, &floats(&[0.0, 1.0, 0.0, 1.0]));
    // Fill [16..16384) with bright RED canary (1, 0, 0, 0): any OOB leak turns GREEN into YELLOW!
    let canary = floats(&[1.0, 0.0, 0.0, 0.0]);
    for off in (16..slab.len).step_by(16) {
        slab.write(off, &canary);
    }

    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let ps32 = ps_cb0_plus_tail(2, 1);
    let ps4800 = ps_cb0_plus_tail(300, 299);
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: SLAB,
            desc: BufferDesc {
                size: slab.len as u32,
                bind_flags: 4,
                usage: 2,
                cpu_access: 0x10000,
                ..Default::default()
            },
            init: Data::None,
        },
        Cmd::CreateShader {
            id: PS_PAIR_32,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps32),
        },
        Cmd::CreateShader {
            id: PS_PAIR_4800,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps4800),
        },
    ]);
    rig.exec_cmds(&[
        Ext::BufferMemory {
            buffer: SLAB,
            addr: slab.addr(),
            len: slab.len as u64,
        },
        Ext::CbSlab { buffer: SLAB },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    let left = half(0.0);
    let right = half(8.0);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        // Left half: 32-byte declared shader reading cb0[0] + cb0[1] from size=16 slice.
        Cmd::SetState {
            state: PipelineState {
                ps: PS_PAIR_32,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer: SLAB,
            offset: 0,
            size: 16,
        },
        DRAW,
        // Right half: 4800-byte declared shader (> 4 KiB) reading cb0[0] + cb0[299] from same
        // size=16 slice (exercises Transient::upload_padded).
        Cmd::SetState {
            state: PipelineState {
                ps: PS_PAIR_4800,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let f = &rig.frames[0];
    assert_eq!(
        f.px(4, 8),
        GREEN,
        "32-byte shader must read zeros at cb0[1], not the canary in the next slice"
    );
    assert_eq!(
        f.px(12, 8),
        GREEN,
        "4800-byte shader must read zeros at cb0[299], not the canary in the next slice"
    );
    // Destroy SLAB and wait via Fence before dropping `slab` host memory.
    rig.exec_cmds(&[Cmd::Destroy { id: SLAB }, Cmd::Fence { value: 1 }]);
    drop(rig);
}

/// (G2) Two draws in the same pass backed by two discarded 256-byte-aligned slices of the
/// same `Ext::BufferMemory` slab render distinct RED and GREEN halves.
#[test]
fn two_draws_one_cb_discarded_between_in_same_pass() {
    vmmate_gpulock::gpu_test_guard!();
    let mut slab = PageBuf::new(16 << 10);
    // Slice 0 at offset 0: RED.
    slab.write(0, &floats(&[1.0, 0.0, 0.0, 1.0]));
    // Slice 1 at offset 256: GREEN (simulating Map(WRITE_DISCARD) between draws).
    slab.write(256, &floats(&[0.0, 1.0, 0.0, 1.0]));

    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // Shader declares cb0[1] (16 B) == slice size (16 B) -> hits zero-copy direct bind path!
    let ps16 = ps_cb0_plus_tail(1, 0);
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: SLAB,
            desc: BufferDesc {
                size: slab.len as u32,
                bind_flags: 4,
                usage: 2,
                cpu_access: 0x10000,
                ..Default::default()
            },
            init: Data::None,
        },
        Cmd::CreateShader {
            id: PS_PAIR_32,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps16),
        },
    ]);
    rig.exec_cmds(&[
        Ext::BufferMemory {
            buffer: SLAB,
            addr: slab.addr(),
            len: slab.len as u64,
        },
        Ext::CbSlab { buffer: SLAB },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    let left = half(0.0);
    let right = half(8.0);
    let pads_before = rig.stats().cb_pad_binds;
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_PAIR_32,
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer: SLAB,
            offset: 0,
            size: 16,
        },
        DRAW,
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer: SLAB,
            offset: 256,
            size: 16,
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.stats().cb_pad_binds - pads_before,
        0,
        "matching-size slab slices must bind zero-copy with zero cb_pad_binds"
    );
    let f = &rig.frames[0];
    assert_eq!(f.px(4, 8), RED, "first draw must see slice 0 (RED)");
    assert_eq!(f.px(12, 8), GREEN, "second draw must see slice 1 (GREEN)");

    rig.exec_cmds(&[Cmd::Destroy { id: SLAB }, Cmd::Fence { value: 1 }]);
    drop(rig);
}

/// (G3) `WRITE_NO_OVERWRITE` on a short `Ext::BufferMemory` slice refreshes the executor's
/// padded copy on the next draw even when no second `SetConstantBuffer` is emitted.
#[test]
fn no_overwrite_on_short_external_cb_refreshes_padded_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let mut slab = PageBuf::new(16 << 10);
    slab.write(0, &floats(&[0.0, 1.0, 0.0, 1.0])); // initial GREEN
    let canary = floats(&[0.0, 0.0, 1.0, 0.0]); // BLUE canary at [16..32)
    slab.write(16, &canary);

    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let ps32 = ps_cb0_plus_tail(2, 1);
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: SLAB,
            desc: BufferDesc {
                size: slab.len as u32,
                bind_flags: 4,
                usage: 2,
                cpu_access: 0x10000,
                ..Default::default()
            },
            init: Data::None,
        },
        Cmd::CreateShader {
            id: PS_PAIR_32,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps32),
        },
    ]);
    rig.exec_cmds(&[
        Ext::BufferMemory {
            buffer: SLAB,
            addr: slab.addr(),
            len: slab.len as u64,
        },
        Ext::CbSlab { buffer: SLAB },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    let left = half(0.0);
    let right = half(8.0);
    // Draw 1 on left half sees GREEN and finishes (present).
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_PAIR_32,
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer: SLAB,
            offset: 0,
            size: 16,
        },
        DRAW,
    ]);
    // Mutate SLAB[0..16) in place (simulating WRITE_NO_OVERWRITE with NO new SetConstantBuffer).
    // (In a real app the app writes a disjoint sub-range; here Draw 1 already encoded via
    // setBytes padded copy, and Draw 2 must re-read SLAB[0..16)!)
    slab.write(0, &floats(&[1.0, 0.0, 0.0, 1.0])); // RED
    rig.exec_cmds(&[
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let f = &rig.frames[0];
    assert_eq!(f.px(4, 8), GREEN, "draw 1 saw GREEN with zero cb0[1]");
    assert_eq!(
        f.px(12, 8),
        RED,
        "draw 2 must re-read mutated external slice (RED) with zero cb0[1]"
    );

    rig.exec_cmds(&[Cmd::Destroy { id: SLAB }, Cmd::Fence { value: 1 }]);
    drop(rig);
}

/// (G4) A regular non-slab buffer bound through a `SetConstantBuffer` window with `size < len`
/// (e.g. D3D11.1 `*SetConstantBuffers1` when `VMMATE_D3D_DYNCB_RING` is off) MUST stay on the
/// exact pre-change path: bound directly with zero padded copies (`cb_pad_binds == 0`,
/// `cb_pad_bytes == 0`), reading the buffer's actual bytes past `size`.
#[test]
fn non_slab_buffer_window_keeps_pre_change_direct_bind_without_copy() {
    vmmate_gpulock::gpu_test_guard!();
    const REGULAR_CB: u32 = 83;
    let mut init = Vec::with_capacity(64);
    init.extend_from_slice(&floats(&[0.0, 1.0, 0.0, 1.0])); // cb0[0]: GREEN
    init.extend_from_slice(&floats(&[1.0, 0.0, 0.0, 0.0])); // cb0[1]: RED
    init.resize(64, 0);

    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // Shader declares cb0[2] (32 B): returns cb0[0] + cb0[1].
    let ps32 = ps_cb0_plus_tail(2, 1);
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: REGULAR_CB,
            desc: BufferDesc {
                size: 64,
                bind_flags: 4,
                usage: 0,
                cpu_access: 0,
                ..Default::default()
            },
            init: Data::Inline(&init),
        },
        Cmd::CreateShader {
            id: PS_PAIR_32,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps32),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);

    let pads_before = rig.stats().cb_pad_binds;
    let pad_bytes_before = rig.stats().cb_pad_bytes;
    let full = [Viewport {
        x: 0.0,
        y: 0.0,
        width: 16.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_PAIR_32,
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetViewports {
            viewports: List::Slice(&full),
        },
        // Non-slab buffer bound with size=16 < len=64 while shader declares 32 B:
        // must NOT trigger slab-range padding/zero-fill.
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer: REGULAR_CB,
            offset: 0,
            size: 16,
        },
        DRAW,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.stats().cb_pad_binds,
        pads_before,
        "non-slab SetConstantBuffer window must bind directly with zero padded copies"
    );
    assert_eq!(
        rig.stats().cb_pad_bytes,
        pad_bytes_before,
        "non-slab SetConstantBuffer window must not copy/zero-fill"
    );
    // Direct bind reads GREEN + RED = YELLOW ([0, 255, 255, 255] in BGRA8).
    let yellow: [u8; 4] = [0, 255, 255, 255];
    assert_eq!(
        rig.frames[0].px(8, 8),
        yellow,
        "non-slab buffer must keep pre-change direct bind behaviour"
    );
}
