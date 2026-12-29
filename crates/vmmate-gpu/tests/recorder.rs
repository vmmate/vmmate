//! vmmate-d3d's recorder (the PE side's platform-independent half, compiled here from
//! its source: the crate itself is a Windows cdylib) driving this executor through a real
//! ring and upload heap: Map(READ) round trips of textures (inline, heap-staged and
//! banded larger than one heap chunk) and buffers, exactly as the D3D11 COM layer issues
//! them.
#![cfg(target_os = "macos")]
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

#[allow(
    dead_code,
    reason = "a production module compiled into the test (the all-on build's switches read through it)"
)]
#[path = "../../vmmate-d3d/src/allon.rs"]
mod allon;
#[allow(
    dead_code,
    reason = "a production module compiled into the test; the test uses only part of it"
)]
#[path = "../../vmmate-d3d/src/bstats.rs"]
mod bstats;
#[allow(
    dead_code,
    reason = "a production module compiled into the test; the test uses only part of it"
)]
#[path = "../../vmmate-d3d/src/fasthash.rs"]
mod fasthash;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder counts pipeline statistics with it)"
)]
#[path = "../../vmmate-d3d/src/pipestats.rs"]
mod pipestats;
#[path = "../../vmmate-d3d/src/prof.rs"]
mod prof;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder reads its switch and policy)"
)]
#[path = "../../vmmate-d3d/src/readback2.rs"]
mod readback2;
#[path = "../../vmmate-d3d/src/recorder.rs"]
mod recorder;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder counts retired memory with it)"
)]
#[path = "../../vmmate-d3d/src/retire2.rs"]
mod retire2;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder reports long waits with it)"
)]
#[path = "../../vmmate-d3d/src/stall.rs"]
mod stall;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder counts fence timeouts in it)"
)]
#[path = "../../vmmate-d3d/src/stats.rs"]
mod stats;

use recorder::{Recorder, Region, Upload};
use std::sync::{Arc, Mutex};
use vmmate_gpu::{ExecError, Executor};
use vmmate_gpucmd::Consumer;
use vmmate_gpucmd::cmd::{Box3, BufferDesc, Texture2DDesc, ViewDesc, ViewKind};

/// The consumer side of a kick: the executor draining the recorder's ring into its heap.
struct Gpu {
    exec: Executor,
    consumer: Consumer,
    heap: *mut u8,
    heap_len: usize,
}

// SAFETY: the heap pointer is the recorder's heap mapping, which outlives the kick hook
// (the recorder drops its hook before its mappings); only the kick, which runs while the
// producer waits, touches it.
unsafe impl Send for Gpu {}

impl Gpu {
    fn kick(&mut self) {
        // SAFETY: see `Gpu`; the producer is blocked in this kick, and owns no range the
        // executor writes (Readback ranges are handed over until their fence completes).
        let heap = unsafe { std::slice::from_raw_parts_mut(self.heap, self.heap_len) };
        self.exec
            .drain_mut(&mut self.consumer, heap, &mut |_| {})
            .expect("no ring error");
    }
}

fn recorder() -> (Recorder, Arc<Mutex<Vec<ExecError>>>) {
    let mut rec = Recorder::new_host().expect("host recorder");
    let (ring, ring_len) = rec.ring_memory();
    let (heap, heap_len) = rec.heap_memory();
    // SAFETY: the ring was initialized by the recorder and outlives the hook.
    let consumer = unsafe { Consumer::attach(ring, ring_len) }.expect("consumer");
    let mut exec = Executor::system_default().expect("Metal device");
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = errors.clone();
    exec.set_error_hook(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
    let mut gpu = Gpu {
        exec,
        consumer,
        heap,
        heap_len,
    };
    rec.set_kick(Box::new(move || gpu.kick()));
    (rec, errors)
}

fn texture(rec: &mut Recorder, w: u32, h: u32, bind_flags: u32, pixels: &[u8]) -> u32 {
    let desc = Texture2DDesc {
        width: w,
        height: h,
        mip_levels: 1,
        array_size: 1,
        format: 28, // R8G8B8A8_UNORM
        sample_count: 1,
        bind_flags,
        ..Default::default()
    };
    let extent = Box3 {
        right: w,
        bottom: h,
        back: 1,
        ..Default::default()
    };
    let up = Upload {
        src: pixels,
        src_pitch: w as usize * 4,
        row_bytes: w as usize * 4,
        rows: h as usize,
        block: 1,
    };
    let init = if pixels.is_empty() {
        vec![]
    } else {
        vec![(up, extent)]
    };
    rec.create_texture2d(desc, &init)
}

fn region(resource: u32, w: u32, h: u32) -> Region {
    Region {
        resource,
        subresource: 0,
        extent: Box3 {
            right: w,
            bottom: h,
            back: 1,
            ..Default::default()
        },
        row_bytes: w as usize * 4,
        rows: h as usize,
        slices: 1,
        block: 1,
    }
}

/// Clear a render target, CopyResource it into a staging texture, Map(READ) the
/// staging texture with a padded pitch: the clear colour, every row.
#[test]
fn map_read_of_a_cleared_render_target_round_trips() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut rec, errors) = recorder();
    let (w, h) = (64, 48);
    let rt = texture(&mut rec, w, h, 0x20 | 0x8, &[]);
    let rtv = rec.create_view(
        ViewKind::RenderTarget,
        ViewDesc {
            resource: rt,
            dimension: 4,
            ..Default::default()
        },
    );
    let staging = texture(&mut rec, w, h, 0, &[]);
    rec.clear_render_target(rtv, [1.0, 0.5, 0.0, 1.0]);
    rec.copy_resource(staging, rt);
    let pitch = w as usize * 4 + 16;
    let mut out = vec![0xabu8; pitch * h as usize];
    assert!(rec.readback(&region(staging, w, h), &mut out, pitch, 0));
    assert_eq!(*errors.lock().unwrap(), vec![]);
    for row in out.chunks(pitch) {
        assert_eq!(
            &row[..w as usize * 4],
            [255u8, 128, 0, 255].repeat(w as usize)
        );
        assert_eq!(&row[w as usize * 4..], [0xab; 16], "padding untouched");
    }
}

/// Textures larger than one heap chunk upload and read back in bands; buffers updated
/// through the heap read back through it.
#[test]
fn banded_texture_and_buffer_readbacks_are_exact() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut rec, errors) = recorder();
    // 2048 x 1100 RGBA8 = 8.6 MiB > the 8 MiB heap chunk: row bands both ways.
    let (w, h) = (2048u32, 1100u32);
    let pixels: Vec<u8> = (0..w * h)
        .flat_map(|i| [i as u8, (i >> 8) as u8, (i >> 16) as u8, 0x5a])
        .collect();
    let tex = texture(&mut rec, w, h, 0x8, &pixels);
    let mut out = vec![0u8; pixels.len()];
    assert!(rec.readback(&region(tex, w, h), &mut out, w as usize * 4, 0));
    assert_eq!(*errors.lock().unwrap(), vec![]);
    assert!(out == pixels, "banded round trip differs");

    let bytes: Vec<u8> = (0..20_000u32).map(|i| (i * 7) as u8).collect();
    let buf = rec.create_buffer(
        BufferDesc {
            size: bytes.len() as u32,
            bind_flags: 1,
            ..Default::default()
        },
        Some(&bytes),
    );
    rec.update_buffer(buf, 100, &[1, 2, 3]);
    let mut back = vec![0u8; bytes.len()];
    assert!(rec.readback_buffer(buf, &mut back));
    let mut want = bytes.clone();
    want[100..103].copy_from_slice(&[1, 2, 3]);
    assert!(back == want, "buffer round trip differs");
    assert_eq!(*errors.lock().unwrap(), vec![]);
}

/// Compute through the recorder, as the COM layer issues it (CreateComputeShader,
/// CreateUnorderedAccessView, CS* bindings, Dispatch, ClearUnorderedAccessViewUint,
/// UpdateSubresource of a UAV buffer, Map(READ)), with a render pass interleaved: exact
/// buffer contents read back.
#[test]
fn compute_through_the_recorder_is_exact() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::cmd::{ShaderStage, UavDesc};
    let (mut rec, errors) = recorder();
    let words = |v: &[u32]| -> Vec<u8> { v.iter().flat_map(|w| w.to_le_bytes()).collect() };
    let src = words(&(0..20).collect::<Vec<u32>>());
    let buffer = |rec: &mut Recorder, bytes: &[u8], bind_flags| {
        rec.create_buffer(
            BufferDesc {
                size: bytes.len() as u32,
                bind_flags,
                misc_flags: 0x20, // ALLOW_RAW_VIEWS
                ..Default::default()
            },
            Some(bytes),
        )
    };
    let a = buffer(&mut rec, &src, 0x8);
    let b = buffer(&mut rec, &[0xee; 96], 0x80);
    let info = buffer(&mut rec, &[0; 8], 0x80);
    let srv = rec.create_view(
        ViewKind::ShaderResource,
        ViewDesc {
            resource: a,
            format: 39,
            dimension: 11,
            mip: 0,
            mip_levels: 20,
            ..Default::default()
        },
    );
    let raw = |rec: &mut Recorder, resource, count| {
        rec.create_uav(UavDesc {
            resource,
            format: 39,
            dimension: 1,
            count,
            flags: 1,
            ..Default::default()
        })
    };
    let (ub, ui) = (raw(&mut rec, b, 24), raw(&mut rec, info, 2));
    let cs = rec.create_shader(ShaderStage::Compute, &shaders::cs::raw_copy());
    // a render pass in progress around it
    let rt = texture(&mut rec, 16, 16, 0x20 | 0x8, &[]);
    let rtv = rec.create_view(
        ViewKind::RenderTarget,
        ViewDesc {
            resource: rt,
            format: 28,
            dimension: 4,
            slices: 1,
            ..Default::default()
        },
    );
    rec.set_render_targets(
        &[recorder::Target {
            view: rtv,
            format: 28,
            samples: 1,
        }],
        None,
    );
    rec.clear_render_target(rtv, [0.0, 1.0, 0.0, 1.0]);
    rec.set_shader(ShaderStage::Compute, cs);
    rec.set_shader_resources(ShaderStage::Compute, 0, &[srv]);
    rec.set_uavs(ShaderStage::Compute, 0, &[ub, ui], None);
    rec.clear_uav(ub, false, [7, 0, 0, 0]);
    rec.dispatch(1, 1, 1);
    let mut out = vec![0u8; 96];
    assert!(rec.readback_buffer(b, &mut out));
    let want: Vec<u32> = (0..20).map(|i| i + 1000).chain([1000; 4]).collect();
    assert_eq!(out, words(&want));
    let mut sizes = vec![0u8; 8];
    assert!(rec.readback_buffer(info, &mut sizes));
    assert_eq!(sizes, words(&[80, 96]));
    // UpdateSubresource of the UAV buffer, a second dispatch, a clear of part of it
    rec.update_buffer(a, 0, &words(&[100, 200]));
    rec.dispatch(1, 1, 1);
    let ub2 = raw(&mut rec, b, 2);
    rec.clear_uav(ub2, false, [9, 9, 9, 9]);
    assert!(rec.readback_buffer(b, &mut out));
    let mut want: Vec<u32> = (0..20).map(|i| i + 1000).chain([1000; 4]).collect();
    want[..2].copy_from_slice(&[9, 9]);
    assert_eq!(out, words(&want));
    // the clear of the render target before the dispatches still happened
    let mut px = vec![0u8; 16 * 16 * 4];
    assert!(rec.readback(&region(rt, 16, 16), &mut px, 64, 0));
    assert!(px.chunks(4).all(|p| p == [0, 255, 0, 255]));
    assert_eq!(*errors.lock().unwrap(), vec![]);
}
