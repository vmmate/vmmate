//! The executor's upload ring (`VMMATE_EXEC_UPLOAD_RING=1`, design exec-upload-ring): 16-bit
//! draws at 2-aligned offsets copy their own indices into the ring instead of a shifted copy
//! of the whole buffer, so rebinding an index buffer per draw makes no MTLBuffer.
//! One test: the switch is read once per process.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data};

/// As frame.rs: ps cb0 = (0.4, 0, -0.3, 0) -> BGRA center, blue corners.
const CENTER: [u8; 4] = [51, 51, 153, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];

fn check_frame(f: &Presented) {
    assert_eq!(f.px(8, 8), CENTER, "center");
    for (x, y) in [(0, 0), (15, 0), (0, 15), (15, 15)] {
        assert_eq!(f.px(x, y), BLUE, "corner {x},{y}");
    }
}

/// A junk index first, then the triangle (the junk is never read).
fn index_rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let idx: Vec<u8> = [9u16, 0, 1, 2, 0]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: 30,
        desc: BufferDesc {
            size: 10,
            bind_flags: 2,
            ..Default::default()
        },
        init: Data::Inline(&idx),
    }]);
    rig
}

/// `draws` draws of the triangle, each after its own SetIndexBuffer.
fn frame<'a>(cb: &'a [u8], bind_offset: u32, start_index: u32, draws: usize) -> Vec<Cmd<'a>> {
    let mut cmds = frame_cmds(cb);
    let draw = Cmd::DrawIndexed {
        index_count: 3,
        instance_count: 1,
        start_index,
        base_vertex: 0,
        start_instance: 0,
    };
    let bind = Cmd::SetIndexBuffer {
        buffer: 30,
        format: 57, // R16_UINT
        offset: bind_offset,
    };
    let rest = cmds.split_off(6);
    for _ in 0..draws {
        cmds.push(bind);
        cmds.push(draw);
    }
    cmds.extend(rest.into_iter().skip(1));
    cmds
}

#[test]
fn the_upload_ring_draws_realigned_indices() {
    vmmate_gpulock::gpu_test_guard!();
    // SAFETY: the only test in this binary, before any executor exists (the switch is read
    // once, at the first executor); nothing else reads the environment concurrently.
    unsafe { std::env::set_var("VMMATE_EXEC_UPLOAD_RING", "1") };
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    for (bind_offset, start_index) in [(2u32, 0u32), (0, 1)] {
        let mut rig = index_rig();
        rig.exec_cmds(&frame(&cb, bind_offset, start_index, 1));
        assert_eq!(
            rig.take_errors(),
            vec![],
            "offset {bind_offset} start {start_index}"
        );
        check_frame(&rig.frames[0]);
        let s = rig.exec.stats();
        assert_eq!(
            (s.index_realigns, s.index_realign_bytes),
            (1, 6),
            "the draw's 3 indices"
        );
        assert_eq!(s.upload_ring_chunks, 1);
    }
    // 32-bit indices: at offset 4 (start 1, 4- but not 8-aligned) they draw in place; at
    // offset 2 (not a multiple of the index size, which D3D11 requires too) the draw is
    // refused, never drawn from a half-sized copy
    {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        let idx: Vec<u8> = [9u32, 0, 1, 2, 0]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect();
        rig.exec_cmds(&[Cmd::CreateBuffer {
            id: 30,
            desc: BufferDesc {
                size: 20,
                bind_flags: 2,
                ..Default::default()
            },
            init: Data::Inline(&idx),
        }]);
        let mut cmds = frame(&cb, 0, 1, 1);
        for c in cmds.iter_mut() {
            if let Cmd::SetIndexBuffer { format, .. } = c {
                *format = 42; // R32_UINT
            }
        }
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![], "32-bit at offset 4");
        check_frame(&rig.frames[0]);
        let mut cmds = frame(&cb, 2, 0, 1);
        for c in cmds.iter_mut() {
            if let Cmd::SetIndexBuffer { format, .. } = c {
                *format = 42;
            }
        }
        rig.exec_cmds(&cmds);
        let errors = rig.take_errors();
        assert_eq!(errors.len(), 1, "32-bit at offset 2 is refused: {errors:?}");
        assert!(
            format!("{errors:?}").contains("multiple of the index size"),
            "{errors:?}"
        );
        assert_eq!(rig.exec.stats().index_realign_bytes, 0, "nothing copied");
    }
    // 64 rebinds per frame: the old shifted copy was made again after every rebind (an
    // MTLBuffer each); the ring makes none once warm
    let mut rig = index_rig();
    const DRAWS: usize = 64;
    let mut made = Vec::new();
    for i in 0..6 {
        let before = vmmate_metal::buffers_created();
        rig.exec_cmds(&frame(&cb, 0, 1, DRAWS));
        assert_eq!(rig.take_errors(), vec![]);
        check_frame(&rig.frames[i]);
        made.push(vmmate_metal::buffers_created() - before);
    }
    let s = rig.exec.stats();
    assert_eq!(s.index_realigns, 6 * DRAWS as u64);
    assert_eq!(s.upload_ring_chunks, 1, "one chunk, recycled");
    assert!(
        made[2..].iter().all(|&n| n < DRAWS as u64 / 4),
        "MTLBuffers made per frame: {made:?}"
    );
    // the ring's 16-aligned offsets pass Metal's API validation
    if std::env::var_os("MTL_DEBUG_LAYER").is_none() {
        passes_metal_validation(&["the_upload_ring_draws_realigned_indices"]);
    }
}
