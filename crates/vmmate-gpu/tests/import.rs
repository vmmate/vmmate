//! Imported IOSurfaces (protocol 1.9 `Ext::ImportSurface`): the executor adopts the use
//! the producer took for the import and holds it while its plane textures exist and the GPU may still read them, so a
//! decoder's pool (CVPixelBufferPool skips surfaces in use) does not reuse it under that
//! work; the use goes back once the textures are destroyed and that work completed, and
//! on executor teardown.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext};
use vmmate_metal::IoSurface;

/// '420v' (NV12, video range)
const FOURCC_NV12: u32 = 0x3432_3076;
const NV12: u32 = 103;
const R8_UNORM: u32 = 61;

fn import(luma: u32, chroma: u32, surface: u32) -> Any<'static> {
    Ext::ImportSurface {
        luma,
        chroma,
        format: NV12,
        width: 64,
        height: 64,
        surface,
    }
    .into()
}

/// A surface as the media layer hands it out: one use taken for the import, which the
/// executor adopts (Ext::ImportSurface).
fn handed(w: u32, h: u32) -> IoSurface {
    let s = IoSurface::new_biplanar(w, h, FOURCC_NV12, 1).expect("surface");
    s.take_use();
    assert_eq!(s.use_count(), 1);
    s
}

fn count_reaches(s: &IoSurface, want: i32, within: Duration) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if s.use_count() == want {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    s.use_count() == want
}

/// Held while the planes exist (across copies reading them), given back after Destroy
/// once the GPU finished: never while a copy that reads the plane is still running.
#[test]
fn an_imported_surface_is_in_use_until_its_textures_are_gone_and_the_gpu_is_done() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let s = handed(64, 64);
    rig.exec_cmds(&[
        import(700, 701, s.id()),
        Any::from(Cmd::CreateTexture2D {
            id: 702,
            desc: Texture2DDesc {
                bind_flags: 0x8,
                ..tex_desc(R8_UNORM, 64, 64)
            },
            row_pitch: 0,
            init: Data::None,
        }),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(s.use_count(), 1, "in use while imported");
    assert_eq!(rig.exec.surface_uses_held(), 1);
    // GPU work reading the luma plane, then both planes destroyed in the same drain
    let copies: Vec<Any> = (0..64)
        .map(|_| Ext::CopyResource { dst: 702, src: 700 }.into())
        .chain([
            Cmd::Destroy { id: 700 }.into(),
            Cmd::Destroy { id: 701 }.into(),
        ])
        .collect();
    rig.exec_cmds(&copies);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.exec.surface_uses_held(), 0, "no longer the executor's");
    // given back once that work completed (the reaper's thread); 0 only after it did
    assert!(
        count_reaches(&s, 0, Duration::from_secs(5)),
        "given back after the GPU finished"
    );
}

/// One plane destroyed: still in use (the other plane may be read); both: given back.
#[test]
fn both_planes_must_go_before_the_use_is_given_back() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let s = handed(64, 64);
    rig.exec_cmds(&[import(710, 711, s.id()), Cmd::Destroy { id: 710 }.into()]);
    assert_eq!(rig.take_errors(), vec![]);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(s.use_count(), 1, "the chroma plane still exists");
    rig.exec_cmds(&[Cmd::Destroy { id: 711 }]);
    assert!(count_reaches(&s, 0, Duration::from_secs(5)), "given back");
}

/// Executor teardown with planes still imported gives the use back.
#[test]
fn teardown_gives_imported_surfaces_back() {
    vmmate_gpulock::gpu_test_guard!();
    let s = handed(64, 64);
    {
        let mut rig = Rig::new();
        rig.exec_cmds(&[import(720, 721, s.id())]);
        assert_eq!(rig.take_errors(), vec![]);
        assert_eq!(s.use_count(), 1);
    }
    assert_eq!(s.use_count(), 0, "given back when the executor goes");
}

/// A refused import gives the adopted use back at once.
#[test]
fn a_refused_import_gives_its_use_back() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let s = handed(64, 32);
    // 64x64 over a 64x32 surface: refused
    rig.exec_cmds(&[import(730, 731, s.id())]);
    assert_eq!(rig.take_errors().len(), 1, "refused");
    assert_eq!(s.use_count(), 0);
    assert_eq!(rig.exec.surface_uses_held(), 0);
}

/// A clear of an imported plane held for folding (not yet encoded) when the planes are
/// destroyed is encoded before the use goes back: once the count is 0, the surface holds
/// the cleared value (a use given back with the clear still held would let the pool
/// reuse the surface under it).
#[test]
fn a_held_clear_is_encoded_before_the_use_goes_back() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let s = handed(64, 64);
    let rtv = ViewDesc {
        resource: 740,
        format: R8_UNORM,
        dimension: 4, // D3D11_RTV_DIMENSION_TEXTURE2D
        mip: 0,
        mip_levels: 1,
        first_slice: 0,
        slices: 1,
    };
    rig.exec_cmds(&[
        import(740, 741, s.id()),
        Any::from(Cmd::CreateView {
            id: 742,
            kind: ViewKind::RenderTarget,
            desc: rtv,
        }),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.exec_cmds(&[
        Cmd::ClearRenderTargetView {
            rtv: 742,
            color: [0.5, 0.0, 0.0, 0.0],
        },
        Cmd::Destroy { id: 742 },
        Cmd::Destroy { id: 740 },
        Cmd::Destroy { id: 741 },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert!(count_reaches(&s, 0, Duration::from_secs(5)), "given back");
    let mut luma = 0u8;
    assert!(s.write_plane(0, |m, _| luma = m[0]));
    assert!((127..=128).contains(&luma), "the clear ran first: {luma}");
}

/// A decoder-like surface (planes report 64x56, memory holds 64 rows): the coded size
/// imports, and the padding rows read back; past the memory, or of the wrong format, is
/// refused (`surface_import_check`, which the bridge also offers synchronously).
#[test]
fn coded_size_imports_over_a_visible_size_surface_and_past_its_memory_is_refused() {
    vmmate_gpulock::gpu_test_guard!();
    let s = IoSurface::new_biplanar_padded(64, 56, 8, FOURCC_NV12, 1).expect("surface");
    assert_eq!(vmmate_gpu::surface_import_check(&s, NV12, 64, 64), Ok(()));
    assert_eq!(
        vmmate_gpu::surface_import_check(&s, NV12, 64, 66),
        Err(vmmate_gpu::ImportRefusal::PastMemory)
    );
    assert_eq!(
        vmmate_gpu::surface_import_check(&s, NV12, 66, 64),
        Err(vmmate_gpu::ImportRefusal::PastMemory)
    );
    assert!(
        vmmate_gpu::surface_import_check(&s, 104, 64, 64).is_err(),
        "P010 over NV12"
    );
    assert!(vmmate_gpu::surface_import_check(&s, NV12, 0, 64).is_err());
    assert!(vmmate_gpu::surface_import_check(&s, NV12, u32::MAX - 1, 2).is_err());
    let mut rig = Rig::new();
    // one use handed out per import, as the media layer does
    s.take_use();
    rig.exec_cmds(&[import(750, 751, s.id())]);
    assert_eq!(rig.take_errors(), vec![], "64x64 over the 64x56 planes");
    s.take_use();
    rig.exec_cmds(&[Ext::ImportSurface {
        luma: 752,
        chroma: 753,
        format: NV12,
        width: 64,
        height: 66,
        surface: s.id(),
    }]);
    assert_eq!(rig.take_errors().len(), 1, "past the memory: refused");
    assert_eq!(
        rig.exec.surface_uses_held(),
        1,
        "only the first import holds a use"
    );
    assert_eq!(s.use_count(), 1, "the refused import's use given back");
}

/// An import refused for its ids (one not fresh) also gives the adopted use back; the
/// first import's use stays.
#[test]
fn an_import_refused_for_its_ids_gives_the_use_back() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let first = handed(64, 64);
    let second = handed(64, 64);
    rig.exec_cmds(&[import(760, 761, first.id())]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.exec_cmds(&[import(760, 762, second.id())]);
    assert_eq!(rig.take_errors().len(), 1, "id 760 is not fresh");
    assert_eq!(second.use_count(), 0, "the refused import's use given back");
    assert_eq!(first.use_count(), 1, "the made import's use held");
}

/// perf-quickwins: an imported plane rewritten whole by the CPU never flips linear (a
/// recreated texture would leave the IOSurface the decoder keeps writing), while a texture
/// the executor made itself flips on its 4th whole upload.
#[test]
fn imported_planes_never_flip_linear() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let s = handed(64, 64);
    rig.exec_cmds(&[
        import(770, 771, s.id()),
        Any::from(Cmd::CreateTexture2D {
            id: 772,
            desc: Texture2DDesc {
                bind_flags: 0x8,
                ..tex_desc(R8_UNORM, 64, 64)
            },
            row_pitch: 0,
            init: Data::None,
        }),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let px = vec![9u8; 64 * 64];
    let upload = |id| -> Any {
        Cmd::UpdateSubresource {
            id,
            subresource: 0,
            dst_box: None,
            row_pitch: 64,
            depth_pitch: 0,
            data: Data::Inline(&px),
        }
        .into()
    };
    let cmds: Vec<Any> = (0..6).map(|_| upload(770)).collect();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.stats().texture_linear_flips,
        0,
        "the luma plane stays on its surface"
    );
    assert_eq!(rig.exec.surface_uses_held(), 1);
    let cmds: Vec<Any> = (0..4).map(|_| upload(772)).collect();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.stats().texture_linear_flips,
        1,
        "the executor's own texture flips"
    );
}
