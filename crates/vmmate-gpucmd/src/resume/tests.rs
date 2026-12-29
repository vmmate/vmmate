use super::*;
use crate::cmd::{
    ColorAttachment, DepthAttachment, LoadAction, UavDesc, VertexBuffer, ViewDesc, ViewKind,
};
use crate::wire::List;

fn view(id: u32, resource: u32) -> Any<'static> {
    Any::Core(Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            format: 0,
            dimension: 0,
            mip: 0,
            mip_levels: 1,
            first_slice: 0,
            slices: 1,
        },
    })
}

fn uav(id: u32, resource: u32) -> Any<'static> {
    Any::Ext(Ext::CreateUnorderedAccessView {
        id,
        desc: UavDesc {
            resource,
            format: 0,
            dimension: 1,
            mip: 0,
            first: 0,
            count: 1,
            flags: 0,
        },
    })
}

const NO_DEPTH: DepthAttachment = DepthAttachment {
    dsv: 0,
    depth_load: 0,
    clear_depth: 0.0,
    stencil_load: 0,
    clear_stencil: 0,
};

fn pass(colors: &[ColorAttachment]) -> Any<'_> {
    Any::Core(Cmd::BeginPass {
        colors: List::Slice(colors),
        depth: NO_DEPTH,
    })
}

fn bind_uavs(views: &[u32]) -> Any<'_> {
    Any::Ext(Ext::SetUnorderedAccessViews {
        stage: ShaderStage::Pixel,
        start_slot: 0,
        views: List::Slice(views),
        counts: List::Slice(&[]),
    })
}

fn srvs(stage: ShaderStage, views: &[u32]) -> Any<'_> {
    Any::Core(Cmd::SetShaderResources {
        stage,
        start_slot: 0,
        views: List::Slice(views),
    })
}

const RT: [ColorAttachment; 1] = [ColorAttachment {
    rtv: 50,
    load: LoadAction::Load,
    clear: [0.0; 4],
}];

/// Texture 1 (SRV 11, UAV 21), texture 2 (SRV 12), render target view 50 of texture 5.
fn setup() -> Tracker {
    let mut t = Tracker::new();
    for c in [view(11, 1), uav(21, 1), view(12, 2), view(50, 5)] {
        t.observe(&c);
    }
    t.observe(&pass(&RT));
    t
}

fn written(t: &mut Tracker) -> Pending {
    let mut p = Pending::default();
    t.uav_writes(&mut p);
    p
}

#[test]
fn modes() {
    assert_eq!(
        Mode::parse(None),
        Mode::On,
        "on by default since the all-on build"
    );
    assert_eq!(Mode::parse(Some("0")), Mode::Off);
    assert_eq!(Mode::parse(Some("1")), Mode::On);
    assert_eq!(Mode::parse(Some(" log")), Mode::Log);
    assert_eq!(Mode::parse(Some("yes")), Mode::Off);
}

#[test]
fn a_draw_away_from_the_written_resource_continues() {
    let mut t = setup();
    t.observe(&bind_uavs(&[21]));
    let p = written(&mut t);
    assert!(p.contains(1) && !p.contains(2) && p.wrote());
    // the next pass (same attachments) reads texture 2 only
    t.observe(&pass(&RT));
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), None);
    // reading texture 1 through its SRV conflicts
    t.observe(&srvs(ShaderStage::Vertex, &[11]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    let mut p = p;
    p.clear();
    assert!(!p.wrote());
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn an_unbound_declared_uav_writes_nothing_nameable() {
    let mut t = setup();
    let p = written(&mut t);
    assert!(p.wrote() && !p.is_opaque() && !p.contains(1));
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn the_uav_still_bound_conflicts_and_attachments_count() {
    let mut t = setup();
    t.observe(&bind_uavs(&[21]));
    let p = written(&mut t);
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    // a UAV on the render target's own texture: the next draw renders into it
    let mut t = setup();
    t.observe(&uav(22, 5));
    t.observe(&bind_uavs(&[22]));
    let p = written(&mut t);
    t.observe(&bind_uavs(&[0]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    // and a depth attachment counts like a colour one
    let mut t = setup();
    t.observe(&Any::Core(Cmd::BeginPass {
        colors: List::Slice(&[]),
        depth: DepthAttachment {
            dsv: 50,
            ..NO_DEPTH
        },
    }));
    let mut p = Pending::default();
    p.add(5);
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
}

#[test]
fn buffers_views_counters_and_indirect_arguments() {
    let mut t = setup();
    // UAV 23 over buffer 7 with its counter in buffer 8; SRV 13 over buffer 7
    for c in [uav(23, 7), view(13, 7)] {
        t.observe(&c);
    }
    t.observe(&Any::Ext(Ext::UavCounter {
        view: 23,
        buffer: 8,
        offset: 0,
    }));
    t.observe(&bind_uavs(&[23]));
    let p = written(&mut t);
    assert!(p.contains(7) && p.contains(8));
    t.observe(&pass(&RT));
    assert_eq!(t.conflict(&p, None), None);
    assert_eq!(t.conflict(&p, Some(8)), Some(Split::Conflict));
    t.observe(&Any::Core(Cmd::SetVertexBuffers {
        start_slot: 3,
        buffers: List::Slice(&[VertexBuffer {
            buffer: 7,
            stride: 16,
            offset: 0,
        }]),
    }));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    t.observe(&pass(&RT));
    t.observe(&srvs(ShaderStage::Geometry, &[13]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    t.observe(&pass(&RT));
    t.observe(&Any::Core(Cmd::SetConstantBuffer {
        stage: ShaderStage::Pixel,
        slot: 2,
        buffer: 8,
        offset: 0,
        size: 0,
    }));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    t.observe(&Any::Core(Cmd::SetConstantBytes {
        stage: ShaderStage::Pixel,
        slot: 2,
        bytes: &[0; 16],
    }));
    assert_eq!(t.conflict(&p, None), None);
    t.observe(&Any::Core(Cmd::SetIndexBuffer {
        buffer: 7,
        format: 57,
        offset: 0,
    }));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
}

#[test]
fn unknowns_are_opaque() {
    // a placed resource, an unknown view, heap tables
    let mut t = setup();
    t.observe(&Any::Ext(Ext::Place {
        resource: 2,
        heap: 9,
        offset: 0,
        size: 0,
    }));
    t.observe(&bind_uavs(&[21]));
    let p = written(&mut t);
    t.observe(&bind_uavs(&[0]));
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    t.observe(&srvs(ShaderStage::Pixel, &[99]));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    t.observe(&srvs(ShaderStage::Pixel, &[0]));
    assert_eq!(t.conflict(&p, None), None);
    let tables = |res| {
        Any::Ext(Ext::HeapTables {
            stage: ShaderStage::Pixel,
            res,
            smp: 0,
            bases: List::Slice(&[]),
        })
    };
    t.observe(&tables(1));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    let mut q = Pending::default();
    t.uav_writes(&mut q);
    assert!(q.is_opaque());
    // compute heap tables are not a graphics footprint
    t.observe(&tables(0));
    t.observe(&Any::Ext(Ext::HeapTables {
        stage: ShaderStage::Compute,
        res: 1,
        smp: 0,
        bases: List::Slice(&[]),
    }));
    assert_eq!(t.conflict(&p, None), None);
    // a bound view destroyed, its id reused for a view of another texture
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    t.observe(&Any::Core(Cmd::Destroy { id: 12 }));
    t.observe(&view(12, 3));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
}

#[test]
fn stale_ids_are_opaque() {
    let mut p = Pending::default();
    p.add(1);
    // a doubly created view id: the executor keeps the first view
    let mut t = setup();
    t.observe(&view(11, 3));
    t.observe(&srvs(ShaderStage::Pixel, &[11]));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    // a destroyed resource whose live view is still bound
    let mut t = setup();
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    t.observe(&Any::Core(Cmd::Destroy { id: 2 }));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    // a reserved texture
    let mut t = setup();
    t.observe(&Any::Ext(Ext::ReserveTexture {
        resource: 2,
        tile_w: 1,
        tile_h: 1,
        packed_mip: 0,
    }));
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
}

#[test]
fn compute_bindings_are_not_graphics_footprint() {
    let mut t = setup();
    t.observe(&bind_uavs(&[21]));
    let p = written(&mut t);
    t.observe(&pass(&RT));
    t.observe(&srvs(ShaderStage::Compute, &[11]));
    t.observe(&Any::Ext(Ext::SetUnorderedAccessViews {
        stage: ShaderStage::Compute,
        start_slot: 0,
        views: List::Slice(&[21]),
        counts: List::Slice(&[]),
    }));
    t.observe(&Any::Ext(Ext::SetComputeShader { shader: 4 }));
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn pending_caps_and_stream_output_survives_passes() {
    let mut p = Pending::default();
    for r in 0..Pending::MAX_KEYS as u32 {
        p.add(r);
    }
    assert!(!p.is_opaque());
    p.add(1000);
    assert!(p.is_opaque() && p.contains(5000));
    let mut t = setup();
    t.observe(&Any::Ext(Ext::SetStreamOutputTargets {
        buffers: [7, 0, 0, 0],
        offsets: [0; 4],
    }));
    t.observe(&pass(&RT));
    let mut p = Pending::default();
    p.add(7);
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    t.observe(&Any::Ext(Ext::SetStreamOutputTargets {
        buffers: [0; 4],
        offsets: [0; 4],
    }));
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn slots_past_the_cap_are_opaque_until_the_next_pass() {
    let mut t = setup();
    t.observe(&Any::Core(Cmd::SetShaderResources {
        stage: ShaderStage::Pixel,
        start_slot: 300,
        views: List::Slice(&[12]),
    }));
    let mut p = Pending::default();
    p.add(1);
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    t.observe(&pass(&RT));
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn a_write_after_a_read_since_the_first_uav_write_splits() {
    // D1 reads texture 2 (SRV 12) and writes texture 1 (UAV 21); D2 writes texture 2 (UAV 24)
    let mut t = setup();
    t.observe(&uav(24, 2));
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    t.observe(&bind_uavs(&[21]));
    let p = written(&mut t);
    t.observe(&srvs(ShaderStage::Pixel, &[0]));
    t.observe(&bind_uavs(&[0, 24]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    // a draw between them that read texture 3 makes a later write of texture 3 conflict
    let mut t = setup();
    t.observe(&view(13, 3));
    t.observe(&uav(25, 3));
    t.observe(&bind_uavs(&[21]));
    let mut p = written(&mut t);
    t.observe(&pass(&RT));
    t.observe(&srvs(ShaderStage::Pixel, &[13]));
    assert_eq!(t.conflict(&p, None), None);
    t.note_draw(&mut p, None);
    t.observe(&srvs(ShaderStage::Pixel, &[0]));
    t.observe(&bind_uavs(&[25]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
}

#[test]
fn reads_before_the_first_uav_write_are_tracked() {
    // A samples texture 2 (SRV 12); B writes texture 1 (UAV 21); C writes texture 2 (UAV 24)
    let mut t = setup();
    t.observe(&uav(24, 2));
    let mut p = Pending::default();
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), None);
    t.note_draw(&mut p, None);
    assert!(!p.active() && p.read_any());
    t.observe(&srvs(ShaderStage::Pixel, &[0]));
    t.observe(&bind_uavs(&[21]));
    assert_eq!(t.conflict(&p, None), None);
    t.uav_writes(&mut p);
    t.observe(&bind_uavs(&[0, 24]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    // the first UAV-writing draw of an encoder conflicts with an earlier read too (A -> C)
    let mut t = setup();
    t.observe(&uav(24, 2));
    let mut p = Pending::default();
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    t.note_draw(&mut p, None);
    t.observe(&srvs(ShaderStage::Pixel, &[0]));
    t.observe(&bind_uavs(&[24]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    // a draw that writes nothing does not, and a new encoder forgets the reads
    t.observe(&bind_uavs(&[0]));
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), None);
    p.clear();
    t.observe(&srvs(ShaderStage::Pixel, &[0]));
    t.observe(&bind_uavs(&[24]));
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn a_write_after_a_mesh_draw_splits() {
    // a mesh draw reads texture 2 (its bindings are not followed: opaque reads); the first
    // pixel UAV writer (texture 1) and a draw writing texture 2 must both split
    let mut t = setup();
    t.observe(&uav(24, 2));
    let mut p = Pending::default();
    p.add_opaque_reads();
    assert!(!p.active() && p.read_any());
    t.observe(&bind_uavs(&[21]));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    t.uav_writes(&mut p);
    t.observe(&bind_uavs(&[0, 24]));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    // a draw that writes nothing and reads nothing written continues
    t.observe(&bind_uavs(&[0, 0]));
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), None);
}

fn rtv(id: u32, resource: u32, mip: u32) -> Any<'static> {
    Any::Core(Cmd::CreateView {
        id,
        kind: ViewKind::RenderTarget,
        desc: ViewDesc {
            resource,
            format: 0,
            dimension: 0,
            mip,
            mip_levels: 1,
            first_slice: 0,
            slices: 1,
        },
    })
}

#[test]
fn passes_on_other_views_of_the_same_subresources() {
    let mut t = Tracker::new();
    for c in [
        rtv(60, 6, 0),
        rtv(61, 6, 0),
        rtv(70, 7, 0),
        rtv(71, 7, 0),
        rtv(72, 7, 1),
    ] {
        t.observe(&c);
    }
    let ca = |rtv| ColorAttachment {
        rtv,
        load: LoadAction::Load,
        clear: [0.0; 4],
    };
    t.observe(&pass(&[ca(60), ca(70)]));
    assert!(!t.same_subresources(), "the first pass");
    t.observe(&pass(&[ca(61), ca(71)]));
    assert!(t.same_subresources(), "other views of the same mip levels");
    // RT1 is mip 1 of texture 7 now (a pass the size of the smaller attachment fits both)
    t.observe(&pass(&[ca(61), ca(72)]));
    assert!(!t.same_subresources(), "another mip level");
    t.observe(&pass(&[ca(60), ca(72)]));
    assert!(t.same_subresources());
    t.observe(&pass(&[ca(60)]));
    assert!(!t.same_subresources(), "another slot count");
    // a destroyed texture's views name nothing known
    t.observe(&pass(&[ca(60)]));
    t.observe(&Any::Core(Cmd::Destroy { id: 6 }));
    t.observe(&pass(&[ca(60)]));
    assert!(!t.same_subresources(), "a destroyed texture");
}

#[test]
fn a_pass_merged_by_texture_splits_on_reading_its_attachments() {
    // depth view 51 and a read-only depth view 52 of texture 6, SRV 14 of texture 6
    let mut t = setup();
    for c in [view(51, 6), view(52, 6), view(14, 6)] {
        t.observe(&c);
    }
    t.observe(&Any::Core(Cmd::BeginPass {
        colors: List::Slice(&[]),
        depth: DepthAttachment {
            dsv: 52,
            ..NO_DEPTH
        },
    }));
    let mut p = Pending::default();
    p.merged_by_texture();
    assert!(p.active());
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), None);
    t.observe(&srvs(ShaderStage::Pixel, &[14]));
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));
    // heap tables could reach it too
    t.observe(&srvs(ShaderStage::Pixel, &[0]));
    t.observe(&Any::Ext(Ext::HeapTables {
        stage: ShaderStage::Vertex,
        res: 3,
        smp: 0,
        bases: List::Slice(&[]),
    }));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    p.clear();
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn shared_imported_and_producer_memory_resources_are_opaque() {
    let mut p = Pending::default();
    p.add(1);
    for e in [
        Ext::ShareTexture { id: 2, key: 9 },
        Ext::OpenSharedTexture { id: 2, key: 9 },
        Ext::BufferMemory {
            buffer: 2,
            addr: 0,
            len: 0,
        },
        Ext::ImportSurface {
            luma: 7,
            chroma: 2,
            format: 0,
            width: 1,
            height: 1,
            surface: 0,
        },
    ] {
        let mut t = setup();
        t.observe(&Any::Ext(e));
        t.observe(&srvs(ShaderStage::Pixel, &[12]));
        assert_eq!(t.conflict(&p, None), Some(Split::Opaque), "{e:?}");
    }
}

#[test]
fn a_destroyed_resource_makes_its_older_views_opaque_and_newer_ones_fine() {
    let mut p = Pending::default();
    p.add(1);
    let mut t = setup();
    t.observe(&Any::Core(Cmd::Destroy { id: 2 }));
    t.observe(&srvs(ShaderStage::Pixel, &[12]));
    assert_eq!(t.conflict(&p, None), Some(Split::Opaque));
    // texture 2 made again: a new view of it resolves
    t.observe(&view(15, 2));
    t.observe(&srvs(ShaderStage::Pixel, &[15]));
    assert_eq!(t.conflict(&p, None), None);
}

/// The incremental tracker (`Tracker::with_incremental`) decides every split as the full
/// walk does, on either store.
#[test]
fn incremental_matches_full() {
    lockstep(|| {
        (
            Tracker::with_cuts(false, false),
            Tracker::with_cuts(true, false),
        )
    });
    lockstep(|| {
        (
            Tracker::with_cuts(false, true),
            Tracker::with_cuts(true, true),
        )
    });
}

/// The flat store (`Tracker::with_cuts` `flat`) decides every split as the B-tree
/// store does, with and without incremental tracking and with a seeded hash map.
#[test]
fn flat_matches_tree() {
    lockstep(|| {
        (
            Tracker::with_cuts(false, false),
            Tracker::with_cuts(false, true),
        )
    });
    lockstep(|| {
        (
            Tracker::with_cuts(false, false),
            Tracker::with_cuts(true, true),
        )
    });
    lockstep(|| {
        (
            Tracker::with_cuts(false, false).with_seed(0xd1b5_4a32_d192_ed03),
            Tracker::with_cuts(true, true).with_seed(0xd1b5_4a32_d192_ed03),
        )
    });
}

/// Runs two trackers (`make`'s) through the same random streams of creates, destroys, bindings
/// of every table, aliasing, counters, heap tables, passes, draws, UAV draws and encoder ends,
/// and asserts they decide every split alike and hold the same pending sets.
fn lockstep(make: impl Fn() -> (Tracker, Tracker)) {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % u64::from(n)) as u32
    };
    for round in 0..300 {
        let (mut a, mut b) = make();
        let (mut pa, mut pb) = (Pending::default(), Pending::default());
        let both = |c: &Any<'_>, a: &mut Tracker, b: &mut Tracker| {
            a.observe(c);
            b.observe(c);
        };
        for step in 0..400 {
            // resources 1..=6, SRVs 11..=16, UAVs 21..=24, RTVs 50..=51; slot and stage small
            let r = 1 + next(6);
            let stage = [
                ShaderStage::Vertex,
                ShaderStage::Pixel,
                ShaderStage::Compute,
            ][next(3) as usize];
            let ctx = alloc::format!("round {round} step {step}");
            match next(16) {
                0 => both(&view(11 + next(6), r), &mut a, &mut b),
                1 => both(&uav(21 + next(4), r), &mut a, &mut b),
                2 => both(&rtv(50 + next(2), r, 0), &mut a, &mut b),
                3 => both(
                    &Any::Core(Cmd::Destroy {
                        id: [r, 11 + next(6), 21 + next(4)][next(3) as usize],
                    }),
                    &mut a,
                    &mut b,
                ),
                4 | 5 => {
                    let mut v = [0u32; 3];
                    for x in &mut v {
                        *x = [0, 11 + next(6)][next(4).min(1) as usize];
                    }
                    let n = 1 + next(3) as usize;
                    both(
                        &Any::Core(Cmd::SetShaderResources {
                            stage,
                            // (now and then past the table: overflow)
                            start_slot: if next(32) == 0 { 254 } else { next(4) },
                            views: List::Slice(&v[..n]),
                        }),
                        &mut a,
                        &mut b,
                    );
                }
                6 => both(
                    &Any::Core(Cmd::SetConstantBuffer {
                        stage,
                        slot: next(3),
                        buffer: [0, r][next(4).min(1) as usize],
                        offset: 256 * next(4),
                        size: 256,
                    }),
                    &mut a,
                    &mut b,
                ),
                7 => {
                    let vb = [VertexBuffer {
                        buffer: [0, r][next(4).min(1) as usize],
                        stride: 16,
                        offset: 0,
                    }];
                    both(
                        &Any::Core(Cmd::SetVertexBuffers {
                            start_slot: next(2),
                            buffers: List::Slice(&vb),
                        }),
                        &mut a,
                        &mut b,
                    );
                }
                8 => {
                    let v = [[0, 21 + next(4)][next(3).min(1) as usize]];
                    both(&bind_uavs(&v), &mut a, &mut b);
                }
                9 => {
                    let c = match next(5) {
                        0 => Any::Ext(Ext::BufferMemory {
                            buffer: r,
                            addr: 0x10000,
                            len: 0x10000,
                        }),
                        1 => Any::Ext(Ext::UavCounter {
                            view: 21 + next(4),
                            buffer: [0, r][next(2) as usize],
                            offset: 0,
                        }),
                        2 => Any::Ext(Ext::SetStreamOutputTargets {
                            buffers: [[0, r][next(2) as usize], 0, 0, 0],
                            offsets: [0; 4],
                        }),
                        3 => Any::Ext(Ext::ImportSurface {
                            luma: r,
                            chroma: 1 + next(6),
                            format: 0,
                            width: 16,
                            height: 16,
                            surface: 1,
                        }),
                        _ => Any::Ext(Ext::HeapTables {
                            stage,
                            res: next(2),
                            smp: 0,
                            bases: List::Slice(&[]),
                        }),
                    };
                    both(&c, &mut a, &mut b);
                }
                10 => {
                    let rt = [ColorAttachment {
                        rtv: 50 + next(2),
                        load: LoadAction::Load,
                        clear: [0.0; 4],
                    }];
                    both(&pass(&rt), &mut a, &mut b);
                }
                11 if next(2) == 0 => {
                    pa.clear();
                    pb.clear();
                }
                11 => {
                    pa.merged_by_texture();
                    pb.merged_by_texture();
                }
                12 => {
                    a.uav_writes(&mut pa);
                    b.uav_writes(&mut pb);
                }
                _ => {
                    assert_eq!(a.conflict(&pa, None), b.conflict(&pb, None), "{ctx}");
                    let indirect = [None, Some(r)][next(4).min(1) as usize];
                    a.note_draw(&mut pa, indirect);
                    b.note_draw(&mut pb, indirect);
                }
            }
            assert_eq!(a.conflict(&pa, None), b.conflict(&pb, None), "{ctx}");
            assert_eq!(a.same_subresources(), b.same_subresources(), "{ctx}");
            assert_eq!(
                (pa.wrote, pa.opaque, pa.reads_opaque, pa.merged, &pa.keys),
                (pb.wrote, pb.opaque, pb.reads_opaque, pb.merged, &pb.keys),
                "{ctx}"
            );
            if !pa.reads_opaque {
                assert_eq!(pa.reads, pb.reads, "{ctx}");
            }
        }
    }
}

#[test]
fn persist_pass_keeps_bindings_across_begin_pass() {
    let ca = |rtv| ColorAttachment {
        rtv,
        load: LoadAction::Load,
        clear: [0.0; 4],
    };
    let mut t = setup();
    t.observe(&view(51, 6));
    t.observe(&Any::Ext(Ext::PersistPass { persist: true }));
    t.observe(&pass(&[ca(50)]));
    t.observe(&srvs(ShaderStage::Pixel, &[11]));
    t.observe(&bind_uavs(&[21]));

    // A second BeginPass replaces only attachments; SRV 11 and UAV 21 persist.
    t.observe(&pass(&[ca(51)]));
    let mut p = Pending::default();
    t.uav_writes(&mut p);
    assert!(p.wrote());
    // SRV 11 (res 1) persisted and conflicts with UAV 21 (res 1).
    assert_eq!(t.conflict(&p, None), Some(Split::Conflict));

    // PersistPass(false) resets bindings and restores legacy BeginPass clearing.
    t.observe(&Any::Ext(Ext::PersistPass { persist: false }));
    assert_eq!(t.conflict(&p, None), None);
}

#[test]
fn persist_pass_randomized_parity() {
    let mut seed = 0x51a7_29c3_8b04_1f6du64;
    let mut next = |n: u32| -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % u64::from(n)) as u32
    };
    for (label, make) in [
        (
            "inc-vs-full",
            (|| {
                (
                    Tracker::with_cuts(true, true),
                    Tracker::with_cuts(false, true),
                )
            }) as fn() -> (Tracker, Tracker),
        ),
        (
            "flat-vs-tree",
            (|| {
                (
                    Tracker::with_cuts(true, true),
                    Tracker::with_cuts(true, false),
                )
            }) as fn() -> (Tracker, Tracker),
        ),
    ] {
        for round in 0..80 {
            let (mut a, mut b) = make();
            let (mut pa, mut pb) = (Pending::default(), Pending::default());
            let both = |c: &Any<'_>, a: &mut Tracker, b: &mut Tracker| {
                a.observe(c);
                b.observe(c);
            };
            both(
                &Any::Ext(Ext::PersistPass { persist: true }),
                &mut a,
                &mut b,
            );
            for step in 0..250 {
                let r = 1 + next(6);
                let stage = [
                    ShaderStage::Vertex,
                    ShaderStage::Pixel,
                    ShaderStage::Compute,
                ][next(3) as usize];
                let ctx = alloc::format!("{label} round {round} step {step}");
                match next(12) {
                    0 => both(&view(11 + next(6), r), &mut a, &mut b),
                    1 => both(&uav(21 + next(4), r), &mut a, &mut b),
                    2 => both(&rtv(50 + next(2), r, 0), &mut a, &mut b),
                    3 => both(
                        &Any::Core(Cmd::Destroy {
                            id: [r, 11 + next(6), 21 + next(4)][next(3) as usize],
                        }),
                        &mut a,
                        &mut b,
                    ),
                    4 | 5 => {
                        let v = [[0, 11 + next(6)][next(4).min(1) as usize]];
                        both(
                            &Any::Core(Cmd::SetShaderResources {
                                stage,
                                start_slot: next(4),
                                views: List::Slice(&v),
                            }),
                            &mut a,
                            &mut b,
                        );
                    }
                    6 => {
                        let v = [[0, 21 + next(4)][next(3).min(1) as usize]];
                        both(&bind_uavs(&v), &mut a, &mut b);
                    }
                    7 => {
                        let rt = [ColorAttachment {
                            rtv: 50 + next(2),
                            load: LoadAction::Load,
                            clear: [0.0; 4],
                        }];
                        both(&pass(&rt), &mut a, &mut b);
                    }
                    8 => {
                        both(
                            &Any::Ext(Ext::PersistPass {
                                persist: next(2) == 1,
                            }),
                            &mut a,
                            &mut b,
                        );
                    }
                    9 => {
                        pa.clear();
                        pb.clear();
                    }
                    10 => {
                        a.uav_writes(&mut pa);
                        b.uav_writes(&mut pb);
                    }
                    _ => {
                        let indirect = [None, Some(r)][next(4).min(1) as usize];
                        a.note_draw(&mut pa, indirect);
                        b.note_draw(&mut pb, indirect);
                    }
                }
                assert_eq!(a.conflict(&pa, None), b.conflict(&pb, None), "{ctx}");
                assert_eq!(a.same_subresources(), b.same_subresources(), "{ctx}");
                assert_eq!(
                    (pa.wrote, pa.opaque, pa.reads_opaque, pa.merged, &pa.keys),
                    (pb.wrote, pb.opaque, pb.reads_opaque, pb.merged, &pb.keys),
                    "{ctx}"
                );
                if !pa.reads_opaque {
                    assert_eq!(pa.reads, pb.reads, "{ctx}");
                }
            }
        }
    }
}
