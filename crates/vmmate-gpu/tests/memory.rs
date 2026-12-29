//! Protocol 1.4 `BufferMemory`: a buffer whose contents live in producer memory (D3D11
//! dynamic buffers mapped in place) is drawn from without a copy, switches between
//! regions, reuses a region's wrapper, and a buffer with views gets the bytes by blit.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use vmmate_gpu::ExecError;
use vmmate_gpucmd::Ext;
use vmmate_gpucmd::cmd::{BUFFER_MEMORY_ALIGN, op};

/// Page-aligned, zeroed producer memory (freed on drop).
struct Region {
    ptr: *mut u8,
    layout: Layout,
}

impl Region {
    fn new(bytes: &[u8]) -> Region {
        let align = BUFFER_MEMORY_ALIGN as usize;
        let layout = Layout::from_size_align(bytes.len().next_multiple_of(align), align).unwrap();
        // SAFETY: nonzero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        // SAFETY: fresh allocation of at least bytes.len().
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
        Region { ptr, layout }
    }
    fn cmd(&self) -> Ext<'static> {
        Ext::BufferMemory {
            buffer: VB,
            addr: self.ptr as u64,
            len: self.layout.size() as u64,
        }
    }
    fn write(&self, bytes: &[u8]) {
        // SAFETY: inside the allocation (callers write at most the triangle's size).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr, bytes.len()) };
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout.
        unsafe { dealloc(self.ptr, self.layout) }
    }
}

const CENTER: [u8; 4] = [51, 51, 153, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];

fn frame(rig: &mut Rig) -> [u8; 4] {
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let n = rig.frames.len();
    rig.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames[n].px(8, 8)
}

#[test]
fn buffers_draw_from_producer_memory_and_switch_regions() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    assert_eq!(frame(&mut rig), CENTER, "the buffer's own contents");
    let tri = triangle();
    let a = Region::new(&tri);
    let b = Region::new(&vec![0u8; tri.len()]); // degenerate: nothing drawn
    rig.exec_cmds(&[b.cmd()]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        frame(&mut rig),
        BLUE,
        "region b (all zero) is what is drawn"
    );
    rig.exec_cmds(&[a.cmd()]);
    assert_eq!(frame(&mut rig), CENTER, "region a");
    // Written in place (NO_OVERWRITE style): the next draw sees it, nothing sent.
    a.write(&vec![0u8; tri.len()]);
    assert_eq!(frame(&mut rig), BLUE, "region a rewritten in place");
    a.write(&tri);
    rig.exec_cmds(&[b.cmd(), a.cmd()]);
    assert_eq!(frame(&mut rig), CENTER);
    assert_eq!(rig.stats().memory_switches, 4);
    // An unknown buffer is an error; the bound buffer keeps its region.
    rig.exec_cmds(&[Ext::BufferMemory {
        buffer: 999,
        addr: a.ptr as u64,
        len: BUFFER_MEMORY_ALIGN,
    }]);
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::UnknownId {
            op: op::BUFFER_MEMORY,
            id: 999
        }]
    );
    assert_eq!(frame(&mut rig), CENTER);
}

/// The first `n` commands of a frame (through its draw) and the rest (EndPass, Present):
/// commands pushed between them run while the GPU is busy with the frame.
fn split_frame(ps_cb: &[u8]) -> (Vec<vmmate_gpucmd::Cmd<'_>>, Vec<vmmate_gpucmd::Cmd<'_>>) {
    let mut head = frame_cmds(ps_cb);
    let tail = head.split_off(head.len() - 2);
    (head, tail)
}

/// An update to a buffer over producer memory while the GPU is
/// busy must not rename it (the app keeps writing the producer memory; a renamed copy
/// would freeze its contents). It is blitted in order instead, and later app writes reach
/// the next draw.
#[test]
fn busy_update_of_producer_memory_buffer_is_not_renamed() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let tri = triangle();
    let a = Region::new(&tri);
    rig.exec_cmds(&[a.cmd()]);
    assert_eq!(rig.take_errors(), vec![]);
    let before = rig.stats();
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (head, tail) = split_frame(&ps_cb);
    rig.push(&head);
    rig.push(&[vmmate_gpucmd::Cmd::UpdateSubresource {
        id: VB,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: vmmate_gpucmd::Data::Inline(&tri),
    }]);
    rig.push(&tail);
    rig.run();
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames.pop().unwrap().px(8, 8), CENTER);
    let s = rig.stats();
    assert_eq!(s.renamed_buffers, before.renamed_buffers, "not renamed");
    assert_eq!(s.blit_buffer_updates, before.blit_buffer_updates + 1);
    // The app rewrites its memory (an upload-heap ring): the next frame draws it.
    a.write(&vec![0u8; tri.len()]);
    assert_eq!(frame(&mut rig), BLUE, "producer memory still drawn from");
}

/// A buffer copy into a buffer over producer memory (a readback
/// mapped in place) while the GPU is busy lands in the producer memory.
#[test]
fn busy_copy_into_producer_memory_lands_there() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let tri = triangle();
    let a = Region::new(&tri);
    let zeros = vec![0u8; tri.len()];
    rig.exec_cmds(&[vmmate_gpucmd::Cmd::CreateBuffer {
        id: 31,
        desc: vmmate_gpucmd::cmd::BufferDesc {
            size: tri.len() as u32,
            bind_flags: 1,
            ..Default::default()
        },
        init: vmmate_gpucmd::Data::Inline(&zeros),
    }]);
    rig.exec_cmds(&[a.cmd()]);
    assert_eq!(rig.take_errors(), vec![]);
    let before = rig.stats();
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (head, tail) = split_frame(&ps_cb);
    rig.push(&head);
    rig.push(&[Ext::CopyResource { dst: VB, src: 31 }]);
    rig.push(&tail);
    rig.run();
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.frames.pop().unwrap().px(8, 8),
        CENTER,
        "copy after the draw"
    );
    assert_eq!(rig.stats().renamed_buffers, before.renamed_buffers);
    // Present waited for the GPU: the copy is in the producer memory.
    // SAFETY: the region holds tri.len() bytes.
    let got = unsafe { std::slice::from_raw_parts(a.ptr, tri.len()) };
    assert_eq!(got, &zeros[..], "the copy reached producer memory");
    assert_eq!(frame(&mut rig), BLUE);
}
