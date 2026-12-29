//! D3D11 indirect draws on the GPU (protocol 1.24, `exec/indirect.rs`): the arguments stay
//! in the app's buffer, a validation kernel checks them against the bound buffers, and the
//! image equals the direct draw's. Arguments that would read outside a buffer draw nothing
//! (as the direct draw, which the executor refuses); state the GPU route cannot draw takes
//! the executor's CPU route with the same image.
#![cfg(target_os = "macos")]
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const ARGS: u32 = 40;
const IB: u32 = 41;
const SRC: u32 = 42;
const DXGI_R16_UINT: u32 = 57;
const DXGI_R32_UINT: u32 = 42;
/// Clear (0, 0, 1, 1) as [`Presented::px`] returns it (BGRA).
const CLEAR: [u8; 4] = [255, 0, 0, 255];

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn buffer(rig: &mut Rig, id: u32, bind_flags: u32, bytes: &[u8]) {
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: bytes.len() as u32,
            bind_flags,
            ..Default::default()
        },
        init: Data::Inline(bytes),
    }]);
}

/// The canned scene's draw state. BeginPass starts with nothing bound (the executor's
/// contract), so every pass sets it after its BeginPass.
fn pass_state(rig: &mut Rig) {
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.push(&[
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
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
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &cb,
        },
    ]);
}

/// One frame of the canned scene: the pass and its state, `draw`'s commands, Present.
fn frame(rig: &mut Rig, draw: impl FnOnce(&mut Rig)) -> Presented {
    rig.push(&[Cmd::BeginPass {
        colors: List::Slice(&COLORS),
        depth: DepthAttachment::default(),
    }]);
    pass_state(rig);
    draw(rig);
    rig.push(&[
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 1,
            flags: 0,
        },
    ]);
    rig.run();
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().expect("presented")
}

fn drawn(f: &Presented) -> bool {
    f.px(8, 8) != CLEAR
}

#[test]
fn indirect_draw_matches_the_direct_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let direct = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |r| {
        r.push(&[Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }])
    });
    assert!(drawn(&direct));
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // the arguments at offset 8 of a buffer
    buffer(&mut rig, ARGS, 0, &words(&[7, 7, 3, 1, 0, 0]));
    let f = frame(&mut rig, |r| {
        r.push(&[Ext::DrawIndirect {
            buffer: ARGS,
            offset: 8,
        }])
    });
    assert_eq!(f.pixels, direct.pixels);
    let s = rig.stats();
    assert_eq!((s.indirect_gpu, s.indirect_cpu, s.draws), (1, 0, 1));
}

/// GI1 FFXV: GPU-route indirect draws compiled pipelines for draws whose arguments were empty
/// (the readback route skips those), behind a full ring. On a cache miss the executor reads
/// the arguments first: an empty draw compiles nothing and draws nothing; the same draw with
/// one instance compiles its pipeline once and draws.
#[test]
fn empty_indirect_draw_compiles_no_pipeline() {
    vmmate_gpulock::gpu_test_guard!();
    let mut none = scene(DXGI_R8G8B8A8_UNORM);
    frame(&mut none, |_| {});
    let base = none.stats().pipelines_built;
    for (instances, built, skipped) in [(0, 0, 1), (1, 1, 0)] {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, ARGS, 0, &words(&[3, instances, 0, 0]));
        let f = frame(&mut rig, |r| {
            r.push(&[Ext::DrawIndirect {
                buffer: ARGS,
                offset: 0,
            }])
        });
        assert_eq!(drawn(&f), instances == 1, "{instances} instance(s)");
        let s = rig.stats();
        assert_eq!(
            (
                s.pipelines_built - base,
                s.indirect_skipped_uncompiled,
                s.indirect_gpu,
                s.indirect_miss_syncs
            ),
            (built, skipped, u64::from(instances), 0),
            "{instances} instance(s)"
        );
    }
}

/// Empty arguments a pixel shader wrote earlier in the same pass: the cache miss
/// waits for that write before it reads them (`indirect_miss_syncs`), then skips the draw.
#[test]
fn empty_indirect_draw_waits_for_a_pending_gpu_write() {
    vmmate_gpulock::gpu_test_guard!();
    const WPS: u32 = 43;
    const ARGS_UAV: u32 = 44;
    static BIND: [u32; 1] = [ARGS_UAV];
    static UNBIND: [u32; 1] = [0];
    // the miss path needs a pipeline not built yet (start-up pipelines and the lookahead build it
    // ahead; then the GPU route reads the empty arguments itself and draws nothing either)
    let mut rig = classic_scene(DXGI_R8G8B8A8_UNORM);
    // UNORDERED_ACCESS; non-empty until the shader overwrites them
    buffer(&mut rig, ARGS, 0x80, &words(&[3, 1, 0, 0]));
    let wps = ps_writes_args([3, 0, 0, 0]);
    rig.exec_cmds(&[
        Any::from(Cmd::CreateShader {
            id: WPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&wps),
        }),
        Any::from(Ext::CreateUnorderedAccessView {
            id: ARGS_UAV,
            desc: UavDesc {
                resource: ARGS,
                format: 39, // R32_TYPELESS
                dimension: 1,
                mip: 0,
                first: 0,
                count: 4,
                flags: 1, // RAW
            },
        }),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let uav = |views: &'static [u32]| {
        Any::from(Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Pixel,
            start_slot: 1,
            views: List::Slice(views),
            counts: List::Slice(&[]),
        })
    };
    let f = frame(&mut rig, |r| {
        r.push(&[
            Any::from(Cmd::SetState {
                state: PipelineState { ps: WPS, ..state() },
            }),
            uav(&BIND),
            Any::from(Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }),
            uav(&UNBIND),
            Any::from(Cmd::SetState { state: state() }),
            Any::from(Ext::DrawIndirect {
                buffer: ARGS,
                offset: 0,
            }),
        ])
    });
    assert!(!drawn(&f), "the empty arguments the pixel shader wrote");
    let s = rig.stats();
    assert_eq!(
        (s.indirect_skipped_uncompiled, s.indirect_miss_syncs),
        (1, 1),
        "{s:?}"
    );
}

/// The indexed form: no index or no instance is empty, compiles nothing and draws nothing.
#[test]
fn empty_indexed_indirect_draw_compiles_no_pipeline() {
    vmmate_gpulock::gpu_test_guard!();
    let mut none = scene(DXGI_R8G8B8A8_UNORM);
    frame(&mut none, |_| {});
    let base = none.stats().pipelines_built;
    for (indices, instances, empty) in [(3, 0, true), (0, 1, true), (3, 1, false)] {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, IB, 2, &words(&[0, 1, 2]));
        buffer(&mut rig, ARGS, 0, &words(&[indices, instances, 0, 0, 0]));
        let f = frame(&mut rig, |r| {
            r.push(&[Cmd::SetIndexBuffer {
                buffer: IB,
                format: DXGI_R32_UINT,
                offset: 0,
            }]);
            r.push(&[Ext::DrawIndexedIndirect {
                buffer: ARGS,
                offset: 0,
            }]);
        });
        let s = rig.stats();
        assert_eq!(drawn(&f), !empty, "{indices} x {instances}");
        assert_eq!(
            (s.pipelines_built - base, s.indirect_skipped_uncompiled),
            (u64::from(!empty), u64::from(empty)),
            "{indices} x {instances}"
        );
    }
}

/// The arguments at the draw's offset decide, not those at the buffer's start.
#[test]
fn empty_indirect_draw_reads_its_offset() {
    vmmate_gpulock::gpu_test_guard!();
    for (args, empty) in [
        ([3, 1, 0, 0, 3, 0, 0, 0], true),
        ([3, 0, 0, 0, 3, 1, 0, 0], false),
    ] {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, ARGS, 0, &words(&args));
        let f = frame(&mut rig, |r| {
            r.push(&[Ext::DrawIndirect {
                buffer: ARGS,
                offset: 16,
            }])
        });
        assert_eq!(drawn(&f), !empty, "{args:?}");
        assert_eq!(
            rig.stats().indirect_skipped_uncompiled,
            u64::from(empty),
            "{args:?}"
        );
    }
}

/// A skipped empty draw leaves the bound state as it was (the pipeline still to look up):
/// the direct draw after it in the same pass gets its pipeline (from the prewarm job the skip
/// started: ready, or waited for) and draws the direct image.
#[test]
fn draw_after_a_skipped_empty_indirect_draw_keeps_its_state() {
    vmmate_gpulock::gpu_test_guard!();
    let one = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let direct = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |r| r.push(&[one]));
    let mut none = scene(DXGI_R8G8B8A8_UNORM);
    frame(&mut none, |_| {});
    let base = none.stats().pipelines_built;
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    buffer(&mut rig, ARGS, 0, &words(&[3, 0, 0, 0]));
    let f = frame(&mut rig, |r| {
        r.push(&[Ext::DrawIndirect {
            buffer: ARGS,
            offset: 0,
        }]);
        r.push(&[one]);
    });
    assert_eq!(f.pixels, direct.pixels);
    let s = rig.stats();
    assert_eq!(
        (
            s.indirect_skipped_uncompiled,
            s.pipelines_built - base,
            s.prewarm_ready + s.prewarm_waited
        ),
        (1, 0, 1),
        "{s:?}"
    );
}

/// A skipped empty draw hands its pipeline to a prewarm worker: while that build
/// is pending the draw skips again without compiling; once it is ready the draw takes it and
/// runs on the GPU route, reading no arguments. Either way nothing compiles on the executor.
#[test]
fn empty_indirect_draw_prewarms_its_pipeline_and_skips_while_pending() {
    vmmate_gpulock::gpu_test_guard!();
    let mut none = scene(DXGI_R8G8B8A8_UNORM);
    frame(&mut none, |_| {});
    let base = none.stats().pipelines_built;
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    buffer(&mut rig, ARGS, 0, &words(&[3, 0, 0, 0]));
    let draw = |r: &mut Rig| {
        r.push(&[Ext::DrawIndirect {
            buffer: ARGS,
            offset: 0,
        }])
    };
    assert!(!drawn(&frame(&mut rig, draw)));
    assert_eq!(rig.stats().indirect_skipped_uncompiled, 1);
    // at once: pending (skipped again) or ready (taken), never built here
    assert!(!drawn(&frame(&mut rig, draw)));
    let s = rig.stats();
    assert_eq!(s.indirect_skipped_uncompiled + s.indirect_gpu, 2, "{s:?}");
    assert_eq!(
        (s.pipelines_built - base, s.prewarm_waited),
        (0, 0),
        "{s:?}"
    );
    let t = std::time::Instant::now();
    while rig.stats().prewarm_built < 1 && t.elapsed() < std::time::Duration::from_secs(30) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let skipped = rig.stats().indirect_skipped_uncompiled;
    assert!(!drawn(&frame(&mut rig, draw)));
    let s = rig.stats();
    assert_eq!(
        s.indirect_skipped_uncompiled, skipped,
        "ready: no argument read {s:?}"
    );
    assert_eq!(s.indirect_skipped_uncompiled + s.indirect_gpu, 3, "{s:?}");
    assert_eq!(
        (
            s.pipelines_built - base,
            s.prewarm_ready,
            s.indirect_miss_syncs
        ),
        (0, 1, 0),
        "{s:?}"
    );
}

#[test]
fn indexed_indirect_draws_with_offsets_and_base_vertex() {
    vmmate_gpulock::gpu_test_guard!();
    let direct = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |r| {
        r.push(&[Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }])
    });
    // (index format, index bytes, binding offset, start index, base vertex)
    let mut u16s = Vec::new();
    for v in [9u16, 9, 1, 2, 3, 4] {
        u16s.extend(v.to_le_bytes());
    }
    let cases: [(u32, Vec<u8>, u32, u32, i32); 4] = [
        (DXGI_R32_UINT, words(&[0, 1, 2]), 0, 0, 0),
        (DXGI_R32_UINT, words(&[5, 5, 1, 2, 3]), 4, 1, -1),
        (DXGI_R16_UINT, u16s.clone(), 4, 0, -1),
        // a start index that makes the byte offset 2-aligned (Metal's indirect indexStart,
        // in elements): indices 2, 3, 4; a fetch rounded down to 4 bytes would read 1, 2, 3
        // (vertex -1 after the base vertex) and change the image
        (DXGI_R16_UINT, u16s, 0, 3, -2),
    ];
    for (fmt, ib, ib_offset, start, bv) in cases {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, IB, 2, &ib);
        buffer(&mut rig, ARGS, 0, &words(&[3, 1, start, bv as u32, 0]));
        let f = frame(&mut rig, |r| {
            r.push(&[Cmd::SetIndexBuffer {
                buffer: IB,
                format: fmt,
                offset: ib_offset,
            }]);
            r.push(&[Ext::DrawIndexedIndirect {
                buffer: ARGS,
                offset: 0,
            }]);
        });
        assert_eq!(
            f.pixels, direct.pixels,
            "format {fmt}, start {start}, base {bv}"
        );
        assert_eq!(rig.stats().indirect_gpu, 1);
    }
}

/// Arguments that would read outside a buffer: nothing drawn, no error, no GPU fault.
#[test]
fn out_of_range_arguments_draw_nothing() {
    vmmate_gpulock::gpu_test_guard!();
    let empty = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |_| {});
    assert!(!drawn(&empty), "a frame without a draw reads as not drawn");
    let mut u16s = Vec::new();
    for v in [0u16, 1, 2, 3, 0xffff] {
        u16s.extend(v.to_le_bytes());
    }
    type Case = (&'static str, Option<Vec<u8>>, Vec<u8>);
    let draws: [Case; 7] = [
        ("4 of 3 vertices", None, words(&[4, 1, 0, 0])),
        ("start past the end", None, words(&[3, 1, 1, 0])),
        ("vertex count wraps", None, words(&[u32::MAX, 1, 2, 0])),
        ("index 3", Some(u16s.clone()), words(&[3, 1, 1, 0, 0])),
        (
            "0xffff in a list",
            Some(u16s.clone()),
            words(&[3, 1, 2, 0, 0]),
        ),
        (
            "past the indices",
            Some(u16s.clone()),
            words(&[3, 1, 3, 0, 0]),
        ),
        (
            "negative base vertex",
            Some(u16s),
            words(&[3, 1, 0, (-1i32) as u32, 0]),
        ),
    ];
    for (what, ib, args) in draws {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, ARGS, 0, &args);
        let indexed = ib.is_some();
        if let Some(ib) = &ib {
            buffer(&mut rig, IB, 2, ib);
        }
        let f = frame(&mut rig, |r| {
            if indexed {
                r.push(&[Cmd::SetIndexBuffer {
                    buffer: IB,
                    format: DXGI_R16_UINT,
                    offset: 0,
                }]);
                r.push(&[Ext::DrawIndexedIndirect {
                    buffer: ARGS,
                    offset: 0,
                }]);
            } else {
                r.push(&[Ext::DrawIndirect {
                    buffer: ARGS,
                    offset: 0,
                }]);
            }
        });
        assert!(!drawn(&f), "{what}");
        assert_eq!(rig.stats().indirect_gpu, 1, "{what}");
    }
}

/// An index binding offset at or past the buffer's end must never reach Metal as
/// `indexBufferOffset`: dropped with `VMMATE_ROBUST_VERTEX` on (default); CPU route when off
/// (refuses a non-empty draw).
#[test]
fn index_binding_past_the_buffer_end_draws_nothing() {
    vmmate_gpulock::gpu_test_guard!();
    let mut ib = Vec::new();
    for v in [0u16, 1, 2, 3, 4] {
        ib.extend(v.to_le_bytes());
    }
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    buffer(&mut rig, IB, 2, &ib);
    buffer(&mut rig, ARGS, 0, &words(&[3, 1, 0, 0, 0]));
    let draw = |r: &mut Rig| {
        r.push(&[Cmd::SetIndexBuffer {
            buffer: IB,
            format: DXGI_R16_UINT,
            offset: 64,
        }]);
        r.push(&[Ext::DrawIndexedIndirect {
            buffer: ARGS,
            offset: 0,
        }]);
    };
    let f = frame(&mut rig, draw);
    assert!(!drawn(&f));
    let s = rig.stats();
    assert_eq!(
        (s.indirect_dropped, s.indirect_gpu, s.indirect_cpu),
        (1, 0, 0),
        "{s:?}"
    );

    rig.exec.set_robust_vertex(false);
    rig.push(&[Cmd::BeginPass {
        colors: List::Slice(&COLORS),
        depth: DepthAttachment::default(),
    }]);
    pass_state(&mut rig);
    draw(&mut rig);
    rig.push(&[
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 1,
            flags: 0,
        },
    ]);
    rig.run();
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::OutOfRange {
            op: op::DRAW_INDEXED_INDIRECT,
            what: "index buffer",
            slot: 0,
        }]
    );
    let f = rig.frames.pop().expect("presented");
    assert!(!drawn(&f));
    let s = rig.stats();
    assert_eq!(
        (s.indirect_dropped, s.indirect_gpu, s.indirect_cpu),
        (1, 0, 1),
        "{s:?}"
    );

    // offset exactly at the end (12 bytes of R16 indices, 4-aligned offset 12)
    let mut ib_end = Vec::new();
    for v in [0u16, 1, 2, 3, 4, 5] {
        ib_end.extend(v.to_le_bytes());
    }
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    buffer(&mut rig, IB, 2, &ib_end);
    buffer(&mut rig, ARGS, 0, &words(&[3, 1, 0, 0, 0]));
    let f = frame(&mut rig, |r| {
        r.push(&[Cmd::SetIndexBuffer {
            buffer: IB,
            format: DXGI_R16_UINT,
            offset: 12,
        }]);
        r.push(&[Ext::DrawIndexedIndirect {
            buffer: ARGS,
            offset: 0,
        }]);
    });
    assert!(!drawn(&f));
    let s = rig.stats();
    assert_eq!(
        (s.indirect_dropped, s.indirect_gpu, s.indirect_cpu),
        (1, 0, 0),
        "{s:?}"
    );
}

/// Arguments the GPU wrote earlier in the same frame (a copy into the argument buffer)
/// and arguments updated between frames are the ones drawn.
#[test]
fn arguments_written_on_the_gpu_in_the_same_frame() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    buffer(&mut rig, ARGS, 0, &words(&[0, 0, 0, 0]));
    buffer(&mut rig, SRC, 0, &words(&[3, 1, 0, 0]));
    let f = frame(&mut rig, |r| {
        r.push(&[Cmd::EndPass]);
        r.push(&[Ext::CopyResource {
            dst: ARGS,
            src: SRC,
        }]);
        r.push(&[Cmd::BeginPass {
            colors: List::Slice(&[ColorAttachment {
                rtv: RTV,
                load: LoadAction::Load,
                clear: [0.0; 4],
            }]),
            depth: DepthAttachment::default(),
        }]);
        pass_state(r);
        r.push(&[Ext::DrawIndirect {
            buffer: ARGS,
            offset: 0,
        }]);
    });
    assert!(drawn(&f), "the copied arguments");
    // zero instances written by an update: nothing
    let zero = words(&[3, 0, 0, 0]);
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: ARGS,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&zero),
    }]);
    let f = frame(&mut rig, |r| {
        r.push(&[Ext::DrawIndirect {
            buffer: ARGS,
            offset: 0,
        }])
    });
    assert!(!drawn(&f), "the updated arguments");
}

/// Two indirect draws in one pass, three frames: a kernel splits the pass only while the
/// batch holds earlier work (the first frame at most); once the pass is predicted its
/// batch starts at the pass and the kernels go into the batch's prologue. The images stay
/// the direct draw's.
#[test]
fn kernels_before_the_pass_hoisted_or_split() {
    vmmate_gpulock::gpu_test_guard!();
    let direct = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |r| {
        r.push(&[Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }])
    });
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    buffer(&mut rig, ARGS, 0, &words(&[3, 1, 0, 0]));
    for _ in 0..3 {
        let f = frame(&mut rig, |r| {
            r.push(&[
                Ext::DrawIndirect {
                    buffer: ARGS,
                    offset: 0,
                },
                Ext::DrawIndirect {
                    buffer: ARGS,
                    offset: 0,
                },
            ])
        });
        assert_eq!(f.pixels, direct.pixels);
    }
    let s = rig.stats();
    assert_eq!(s.indirect_gpu, 6);
    eprintln!(
        "indirect: {} hoisted, {} splits",
        s.indirect_hoisted, s.indirect_splits
    );
    assert!(s.indirect_hoisted >= 1, "a predicted pass hoists");
    assert!(s.indirect_splits <= 2, "only before the pass is predicted");
}

/// An index binding offset Metal cannot take (2-aligned 16-bit): the executor reads the
/// arguments itself and runs the direct draw (realigned), same image.
#[test]
fn cpu_route_for_an_unaligned_index_binding() {
    vmmate_gpulock::gpu_test_guard!();
    let direct = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |r| {
        r.push(&[Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }])
    });
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let mut ib = Vec::new();
    for v in [9u16, 0, 1, 2] {
        ib.extend(v.to_le_bytes());
    }
    buffer(&mut rig, IB, 2, &ib);
    buffer(&mut rig, ARGS, 0, &words(&[3, 1, 0, 0, 0]));
    let f = frame(&mut rig, |r| {
        r.push(&[Cmd::SetIndexBuffer {
            buffer: IB,
            format: DXGI_R16_UINT,
            offset: 2,
        }]);
        r.push(&[Ext::DrawIndexedIndirect {
            buffer: ARGS,
            offset: 0,
        }]);
    });
    assert_eq!(f.pixels, direct.pixels);
    let s = rig.stats();
    assert_eq!((s.indirect_gpu, s.indirect_cpu), (0, 1));
}

#[test]
fn indirect_draws_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&[
        "indirect_draw_matches_the_direct_draw",
        "indexed_indirect_draws_with_offsets_and_base_vertex",
        "out_of_range_arguments_draw_nothing",
        "index_binding_past_the_buffer_end_draws_nothing",
        "arguments_written_on_the_gpu_in_the_same_frame",
        "execute_indirect_root_cbvs_per_record",
        "destroyed_root_buffers_leave_the_table",
        "a_root_fill_kernel_that_fails_to_build_runs_nothing",
        "unregistered_root_buffers_leave_the_table",
    ]);
}

/// D3D12 ExecuteIndirect with a root CBV per record (protocol 1.34, `exec/roots.rs`; the
/// D3D12ExecuteIndirect sample's signature, {CBV, Draw}, 24-byte records): each record's draw
/// reads the constant buffer its address names, filled on the GPU, as the direct draw with
/// that buffer bound; the count gate keeps records past the count out; an address that is not
/// 16-aligned reads zeros; after the call the slot holds the list's binding again.
#[test]
fn execute_indirect_root_cbvs_per_record() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::roots::{Kind, NO_SLOT, Op, encode};
    const CBS: u32 = 43;
    const COUNT: u32 = 44;
    const VA: u64 = 1 << 32;
    let a = floats(&[0.5, 0.0, 0.0, 0.0]);
    let b = floats(&[0.0, 0.5, 0.0, 0.0]);
    let mut cbs = vec![0u8; 512];
    cbs[..16].copy_from_slice(&a);
    cbs[256..272].copy_from_slice(&b);
    let direct = |cb: Option<u32>| {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, CBS, 4, &cbs);
        frame(&mut rig, |r| {
            if let Some(offset) = cb {
                r.push(&[Cmd::SetConstantBuffer {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    buffer: CBS,
                    offset,
                    size: 0,
                }]);
            } else {
                r.push(&[Cmd::SetConstantBytes {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    bytes: &[0; 16],
                }]);
            }
            r.push(&[Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }]);
        })
    };
    let (with_a, with_b, zeros) = (direct(Some(0)), direct(Some(256)), direct(None));
    assert_ne!(with_a.pixels, with_b.pixels);
    let base = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |r| {
        r.push(&[Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }])
    });
    // records: the CBV's address (8 bytes), then the draw's arguments
    let mut args = Vec::new();
    for va in [VA, VA + 256, VA + 8] {
        args.extend(va.to_le_bytes());
        args.extend(words(&[3, 1, 0, 0]));
    }
    let ops = encode(&[Op {
        kind: Kind::Cbv,
        at: 0,
        slots: [NO_SLOT, 0, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
    }]);
    for (count, want) in [(1u32, &with_a), (2, &with_b), (3, &zeros)] {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, CBS, 4, &cbs);
        buffer(&mut rig, ARGS, 0, &args);
        buffer(&mut rig, COUNT, 0, &words(&[count]));
        rig.push(&[Ext::BufferVa {
            buffer: CBS,
            va: VA,
            len: 512,
        }]);
        let call = |r: &mut Rig| {
            r.push(&[Ext::IndirectCall {
                args: ARGS,
                first: 0,
                stride: 24,
                n: 3,
                at: 8,
                ops: List::Slice(&ops),
            }]);
            for i in 0..3 {
                r.push(&[
                    Ext::IndirectCount {
                        buffer: COUNT,
                        offset: 0,
                        index: i,
                        work: 0,
                    },
                    Ext::DrawIndirect {
                        buffer: ARGS,
                        offset: 24 * i + 8,
                    },
                ]);
            }
            r.push(&[Ext::IndirectCallEnd]);
        };
        let f = frame(&mut rig, call);
        assert_eq!(f.pixels, want.pixels, "count {count}");
        let s = rig.stats();
        assert_eq!(
            (s.indirect_calls, s.indirect_root_fills),
            (1, 1),
            "count {count}"
        );
        assert_eq!(s.indirect_roots_refused, 0);
        assert_eq!(s.gpu_write_syncs, 0, "no draw waits for the fill");
        assert!(s.indirect_splits <= 1, "one split per call at most");
        // the list's pixel binding is back after the call: a draw right after it in the
        // same pass draws as the scene's own
        let after = frame(&mut rig, |r| {
            call(r);
            r.push(&[Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            }])
        });
        assert_eq!(after.pixels, base.pixels, "count {count}: binding restored");
    }
}

/// A pixel shader that declares no target and stores `args` to the raw UAV u1.
fn ps_writes_args(args: [u32; 4]) -> Vec<u8> {
    use vmmate_dxbc::ShaderKind::Pixel;
    use vmmate_dxbc::asm::{Asm, Opnd, Sig, shader, u};
    let mut a = Asm::new(Pixel, 5, 0);
    shaders::probe::dcl_uav_raw(&mut a, 1);
    a.ins("store_raw", &[u(1, "xyzw"), Opnd::imm1(0), Opnd::imm(args)])
        .ins("ret", &[]);
    shader(&[shaders::pos_in(), Sig::f("COLOR", 0, 0, 1, 0xf)], &[], &a)
}

/// A graphics-stage UAV writes the arguments earlier in the same pass:
/// the indirect draw reads what the draw before it wrote, frame after frame, so
/// never a buffer as the batch found it. From the second frame the pass is predicted, which
/// is when a hoisted kernel would read stale words; a pass that wrote memory keeps its
/// kernels in order instead. Vertex-stage UAVs are refused by the translator (shader.rs),
/// so the pixel stage is the writer here; `Executor::draw` records either stage's writes.
#[test]
fn arguments_written_by_a_pixel_uav_in_the_same_pass() {
    vmmate_gpulock::gpu_test_guard!();
    const WPS: u32 = 43;
    const ARGS_UAV: u32 = 44;
    static BIND: [u32; 1] = [ARGS_UAV];
    static UNBIND: [u32; 1] = [0];
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // UNORDERED_ACCESS
    buffer(&mut rig, ARGS, 0x80, &words(&[0, 0, 0, 0]));
    let wps = ps_writes_args([3, 1, 0, 0]);
    rig.exec_cmds(&[
        Any::from(Cmd::CreateShader {
            id: WPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&wps),
        }),
        Any::from(Ext::CreateUnorderedAccessView {
            id: ARGS_UAV,
            desc: UavDesc {
                resource: ARGS,
                format: 39, // R32_TYPELESS
                dimension: 1,
                mip: 0,
                first: 0,
                count: 4,
                flags: 1, // RAW
            },
        }),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let uav = |views: &'static [u32]| {
        Any::from(Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Pixel,
            start_slot: 1,
            views: List::Slice(views),
            counts: List::Slice(&[]),
        })
    };
    let zero = words(&[0, 0, 0, 0]);
    for i in 0..3 {
        rig.exec_cmds(&[Cmd::UpdateSubresource {
            id: ARGS,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&zero),
        }]);
        let f = frame(&mut rig, |r| {
            r.push(&[
                Any::from(Cmd::SetState {
                    state: PipelineState { ps: WPS, ..state() },
                }),
                uav(&BIND),
                Any::from(Cmd::Draw {
                    vertex_count: 3,
                    instance_count: 1,
                    start_vertex: 0,
                    start_instance: 0,
                }),
                uav(&UNBIND),
                Any::from(Cmd::SetState { state: state() }),
                Any::from(Ext::DrawIndirect {
                    buffer: ARGS,
                    offset: 0,
                }),
            ])
        });
        assert!(drawn(&f), "frame {i}: the arguments the pixel shader wrote");
    }
    let s = rig.stats();
    assert_eq!(s.indirect_gpu, 3);
    assert_eq!(
        s.indirect_hoisted, 0,
        "a pass that wrote memory never hoists its kernels"
    );
}

/// The arguments of [`root_cbv_call`]: one record {CBV at `va`, Draw}, and a count of 1.
fn root_cbv_args(rig: &mut Rig, va: u64) {
    let mut args = va.to_le_bytes().to_vec();
    args.extend(words(&[3, 1, 0, 0]));
    buffer(rig, ARGS, 0, &args);
    buffer(rig, 44, 0, &words(&[1]));
}

/// One call {CBV, Draw} over [`root_cbv_args`].
fn root_cbv_call(rig: &mut Rig) {
    use vmmate_gpucmd::roots::{Kind, NO_SLOT, Op, encode};
    let ops = encode(&[Op {
        kind: Kind::Cbv,
        at: 0,
        slots: [NO_SLOT, 0, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
    }]);
    rig.push(&[Ext::IndirectCall {
        args: ARGS,
        first: 0,
        stride: 24,
        n: 1,
        at: 8,
        ops: List::Slice(&ops),
    }]);
    rig.push(&[
        Ext::IndirectCount {
            buffer: 44,
            offset: 0,
            index: 0,
            work: 0,
        },
        Ext::DrawIndirect {
            buffer: ARGS,
            offset: 8,
        },
        Ext::IndirectCallEnd,
    ]);
}

/// The address table never keeps a destroyed buffer: destroying a
/// registered buffer drops the table, and a buffer created later over the same addresses is
/// what the next call reads.
#[test]
fn destroyed_root_buffers_leave_the_table() {
    vmmate_gpulock::gpu_test_guard!();
    const OLD: u32 = 45;
    const NEW: u32 = 46;
    const VA: u64 = 1 << 32;
    let a = floats(&[0.5, 0.0, 0.0, 0.0]);
    let b = floats(&[0.0, 0.5, 0.0, 0.0]);
    let direct = |cb: &[u8]| {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, OLD, 4, cb);
        frame(&mut rig, |r| {
            r.push(&[
                Cmd::SetConstantBuffer {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    buffer: OLD,
                    offset: 0,
                    size: 0,
                },
                Cmd::Draw {
                    vertex_count: 3,
                    instance_count: 1,
                    start_vertex: 0,
                    start_instance: 0,
                },
            ]);
        })
    };
    let (with_a, with_b) = (direct(&a), direct(&b));
    assert_ne!(with_a.pixels, with_b.pixels);
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    root_cbv_args(&mut rig, VA);
    buffer(&mut rig, OLD, 4, &a);
    rig.push(&[Ext::BufferVa {
        buffer: OLD,
        va: VA,
        len: 16,
    }]);
    let f = frame(&mut rig, root_cbv_call);
    assert_eq!(f.pixels, with_a.pixels);
    assert_eq!(rig.exec.root_table_buffers(), Some(1));
    assert_eq!(rig.stats().indirect_root_buffers, 1);
    rig.exec_cmds(&[Cmd::Destroy { id: OLD }]);
    assert_eq!(
        rig.exec.root_table_buffers(),
        None,
        "the table went with the buffer"
    );
    assert_eq!(rig.stats().indirect_root_buffers, 0);
    // the same addresses, a new buffer
    buffer(&mut rig, NEW, 4, &b);
    rig.push(&[Ext::BufferVa {
        buffer: NEW,
        va: VA,
        len: 16,
    }]);
    let f = frame(&mut rig, root_cbv_call);
    assert_eq!(f.pixels, with_b.pixels, "the new buffer, never the old one");
    let s = rig.stats();
    assert_eq!(
        (s.indirect_root_tables, s.indirect_root_fill_buffers),
        (2, 2)
    );
    assert_eq!(s.indirect_roots_refused, 0);
}

/// A fill kernel that does not build: the GPU hello stops offering root
/// arguments, so producers keep such calls on their CPU route; a call sent anyway draws
/// nothing and is counted.
#[test]
fn a_root_fill_kernel_that_fails_to_build_runs_nothing() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::hello_flags::INDIRECT_ROOTS;
    const CBS: u32 = 45;
    const VA: u64 = 1 << 32;
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    assert!(
        rig.exec.root_fill_ready(),
        "built when the executor started"
    );
    assert_ne!(rig.exec.gpu_hello().flags & INDIRECT_ROOTS, 0);
    assert!(!rig.exec.build_root_fill("kernel void broken( {"));
    assert!(!rig.exec.root_fill_ready());
    assert_eq!(rig.exec.gpu_hello().flags & INDIRECT_ROOTS, 0);
    assert_eq!(rig.stats().indirect_root_fill_failed, 1);
    let empty = frame(&mut scene(DXGI_R8G8B8A8_UNORM), |_| {});
    root_cbv_args(&mut rig, VA);
    buffer(&mut rig, CBS, 4, &floats(&[0.5, 0.0, 0.0, 0.0]));
    rig.push(&[Ext::BufferVa {
        buffer: CBS,
        va: VA,
        len: 16,
    }]);
    let f = frame(&mut rig, root_cbv_call);
    assert_eq!(f.pixels, empty.pixels, "the call drew nothing");
    let s = rig.stats();
    assert_eq!(s.indirect_root_fills, 0);
    assert!(s.indirect_roots_refused >= 1);
}

/// A D3D12 resource released while a descriptor keeps its buffer: the
/// producer's `BufferVa` of length 0 drops the range and the table though the buffer lives,
/// and a call into a new buffer reads that buffer.
#[test]
fn unregistered_root_buffers_leave_the_table() {
    vmmate_gpulock::gpu_test_guard!();
    const KEPT: u32 = 45;
    const NEW: u32 = 46;
    const VA: u64 = 1 << 32;
    const VA2: u64 = (1 << 32) + (64 << 10);
    let b = floats(&[0.0, 0.5, 0.0, 0.0]);
    let with_b = {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, NEW, 4, &b);
        frame(&mut rig, |r| {
            r.push(&[
                Cmd::SetConstantBuffer {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    buffer: NEW,
                    offset: 0,
                    size: 0,
                },
                Cmd::Draw {
                    vertex_count: 3,
                    instance_count: 1,
                    start_vertex: 0,
                    start_instance: 0,
                },
            ]);
        })
    };
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    root_cbv_args(&mut rig, VA);
    buffer(&mut rig, KEPT, 4, &floats(&[0.5, 0.0, 0.0, 0.0]));
    rig.push(&[Ext::BufferVa {
        buffer: KEPT,
        va: VA,
        len: 16,
    }]);
    frame(&mut rig, root_cbv_call);
    assert_eq!(rig.exec.root_table_buffers(), Some(1));
    rig.exec_cmds(&[Ext::BufferVa {
        buffer: KEPT,
        va: VA,
        len: 0,
    }]);
    assert_eq!(
        rig.exec.root_table_buffers(),
        None,
        "unregistered: the table went"
    );
    assert_eq!(
        rig.stats().indirect_root_buffers,
        0,
        "the buffer itself lives on"
    );
    // the call's address now names a new buffer at another range
    rig.exec_cmds(&[Cmd::Destroy { id: ARGS }, Cmd::Destroy { id: 44 }]);
    root_cbv_args(&mut rig, VA2);
    buffer(&mut rig, NEW, 4, &b);
    rig.push(&[Ext::BufferVa {
        buffer: NEW,
        va: VA2,
        len: 16,
    }]);
    let f = frame(&mut rig, root_cbv_call);
    assert_eq!(f.pixels, with_b.pixels);
    let s = rig.stats();
    assert_eq!(
        (s.indirect_roots_refused, s.indirect_root_fills_incomplete),
        (0, 0)
    );
}

/// A buffer renamed while an ExecuteIndirect call has rebound its slot (CB-PAD review): the
/// binding the call saved follows the rename, so after the call the slot reads the updated
/// buffer, not the replaced one.
#[test]
fn a_rename_during_an_indirect_call_follows_the_saved_binding() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::roots::{Kind, NO_SLOT, Op, encode};
    const CBS: u32 = 43;
    const LIST: u32 = 45;
    const VA: u64 = 1 << 32;
    let (old, new) = (floats(&[0.0, 0.0, 0.5, 0.0]), floats(&[0.5, 0.5, 0.0, 0.0]));
    let mut cbs = vec![0u8; 256];
    cbs[..16].copy_from_slice(&floats(&[0.5, 0.0, 0.0, 0.0]));
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let with = |bytes: &[u8]| {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        buffer(&mut rig, LIST, 4, bytes);
        frame(&mut rig, |r| {
            r.push(&[
                Cmd::SetConstantBuffer {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    buffer: LIST,
                    offset: 0,
                    size: 0,
                },
                draw,
            ])
        })
    };
    let (want_old, want_new) = (with(&old), with(&new));
    assert_ne!(want_old.pixels, want_new.pixels);
    let mut args = Vec::new();
    args.extend(VA.to_le_bytes());
    args.extend(words(&[3, 1, 0, 0]));
    let ops = encode(&[Op {
        kind: Kind::Cbv,
        at: 0,
        slots: [NO_SLOT, 0, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
    }]);
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    buffer(&mut rig, CBS, 4, &cbs);
    buffer(&mut rig, ARGS, 0, &args);
    buffer(&mut rig, LIST, 4, &old);
    rig.push(&[Ext::BufferVa {
        buffer: CBS,
        va: VA,
        len: 256,
    }]);
    let renamed = rig.stats().renamed_buffers;
    let f = frame(&mut rig, |r| {
        r.push(&[Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer: LIST,
            offset: 0,
            size: 0,
        }]);
        r.push(&[Ext::IndirectCall {
            args: ARGS,
            first: 0,
            stride: 24,
            n: 1,
            at: 8,
            ops: List::Slice(&ops),
        }]);
        r.push(&[Ext::DrawIndirect {
            buffer: ARGS,
            offset: 8,
        }]);
        // the GPU holds the pass: renamed while the call holds the list's binding
        r.push(&[Cmd::UpdateSubresource {
            id: LIST,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&new),
        }]);
        r.push(&[Ext::IndirectCallEnd]);
        r.push(&[draw]);
    });
    let s = rig.stats();
    assert!(s.renamed_buffers > renamed, "renamed during the call");
    assert_eq!(s.indirect_roots_refused, 0);
    assert_eq!(
        f.pixels, want_new.pixels,
        "the restored binding is the live buffer"
    );
}
