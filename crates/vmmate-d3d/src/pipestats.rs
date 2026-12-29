//! D3D11 pipeline statistics counted on the CPU (`VMMATE_D3D11_QUERIES=1`, block QP1,
//! docs/designs/d3d11-queries.md).
//!
//! Apple GPUs expose no pipeline-statistics counter set (Metal's `MTLCommonCounterSetStatistic`
//! exists on AMD and Intel Macs only), so a `D3D11_QUERY_PIPELINE_STATISTICS` result is the
//! sum of what the recorder knows about each draw and dispatch between Begin and End:
//!
//! | field | value | kind |
//! |---|---|---|
//! | IAVertices | vertices (or indices) x instances | exact |
//! | IAPrimitives | primitives (patches) of the topology x instances | exact; an upper bound for indexed strips (a strip-cut index splits a strip) |
//! | VSInvocations | IAVertices | exact without index reuse, else an upper bound |
//! | HSInvocations | patches x instances with a hull shader bound | exact |
//! | DSInvocations | 0 | GPU-only (tessellation factors) |
//! | GSInvocations | input primitives x instances x dcl_gs_instances | exact without tessellation; with it, patches x instances x dcl_gs_instances, a lower bound |
//! | GSPrimitives | fixed output x invocations, else one per invocation | exact when fixed (a lower bound with tessellation), else an estimate |
//! | CInvocations | primitives reaching the rasterizer (0 when it is off) | exact without GS or tessellation, else estimate (GS) or lower bound (tessellation) |
//! | CPrimitives | CInvocations | estimate (clipping may split or drop) |
//! | PSInvocations | 0 | GPU-only |
//! | CSInvocations | groups x threads per group (Dispatch) | exact; DispatchIndirect not counted |
//!
//! Draws whose counts live in GPU memory (DrawAuto, Draw*Indirect, DispatchIndirect) add
//! nothing. Every sum saturates: app-controlled counts can never wrap.

/// `VMMATE_D3D11_QUERIES` (default on since FL1, 2026-11-10; `0` off, the kill switch; one
/// switch for the block): D3D11 pipeline statistics counted here, and event-query polls that
/// read the completed fence without the recorder's lock. Off: statistics read zero and polls
/// take the locked path. Read once per process.
pub fn switch() -> bool {
    #[cfg(test)]
    match TEST_SWITCH.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch_on(std::env::var("VMMATE_D3D11_QUERIES").ok().as_deref()))
}

fn switch_on(v: Option<&str>) -> bool {
    v != Some("0")
}

/// Tests: 0 reads the environment, 1 forces the switch off, 2 on.
#[cfg(test)]
pub(crate) static TEST_SWITCH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Tests: the switch forced for one test, serialised with every other test that forces it
/// (a static mutex: the switch is process-global, and cargo runs tests on parallel threads),
/// reset on drop.
#[cfg(test)]
pub(crate) struct TestSwitch(
    #[allow(dead_code, reason = "held for its drop")] std::sync::MutexGuard<'static, ()>,
);

#[cfg(test)]
impl TestSwitch {
    fn hold(v: u8) -> TestSwitch {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        TEST_SWITCH.store(v, std::sync::atomic::Ordering::Relaxed);
        TestSwitch(g)
    }
    pub(crate) fn on() -> TestSwitch {
        Self::hold(2)
    }
    pub(crate) fn off() -> TestSwitch {
        Self::hold(1)
    }
}

#[cfg(test)]
impl Drop for TestSwitch {
    fn drop(&mut self) {
        TEST_SWITCH.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// `D3D11_QUERY_DATA_PIPELINE_STATISTICS`, in its field order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipeStats {
    pub ia_vertices: u64,
    pub ia_primitives: u64,
    pub vs_invocations: u64,
    pub gs_invocations: u64,
    pub gs_primitives: u64,
    pub c_invocations: u64,
    pub c_primitives: u64,
    pub ps_invocations: u64,
    pub hs_invocations: u64,
    pub ds_invocations: u64,
    pub cs_invocations: u64,
}

/// Bytes of `D3D11_QUERY_DATA_PIPELINE_STATISTICS` (D3D10's is the first 64).
pub const SIZE: usize = 88;

impl PipeStats {
    fn fields(&self) -> [u64; 11] {
        [
            self.ia_vertices,
            self.ia_primitives,
            self.vs_invocations,
            self.gs_invocations,
            self.gs_primitives,
            self.c_invocations,
            self.c_primitives,
            self.ps_invocations,
            self.hs_invocations,
            self.ds_invocations,
            self.cs_invocations,
        ]
    }

    /// What happened since `begin` (a snapshot taken earlier of the same totals).
    pub fn since(&self, begin: &PipeStats) -> PipeStats {
        let (a, b) = (self.fields(), begin.fields());
        let d = |i: usize| a[i].saturating_sub(b[i]);
        PipeStats {
            ia_vertices: d(0),
            ia_primitives: d(1),
            vs_invocations: d(2),
            gs_invocations: d(3),
            gs_primitives: d(4),
            c_invocations: d(5),
            c_primitives: d(6),
            ps_invocations: d(7),
            hs_invocations: d(8),
            ds_invocations: d(9),
            cs_invocations: d(10),
        }
    }

    /// Little-endian `D3D11_QUERY_DATA_PIPELINE_STATISTICS` into `out` (as many bytes as fit;
    /// the rest of `out` is left alone).
    pub fn write_le(&self, out: &mut [u8]) {
        let mut bytes = [0u8; SIZE];
        for (i, v) in self.fields().iter().enumerate() {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        let n = out.len().min(SIZE);
        out[..n].copy_from_slice(&bytes[..n]);
    }

    /// Adds one draw.
    pub fn add_draw(&mut self, d: &DrawShape) {
        let inst = u64::from(d.instances);
        let topo = Topology::from_d3d(d.topology);
        let prims = topo.map_or(0, |t| t.primitives(d.count));
        let ia_vertices = u64::from(d.count).saturating_mul(inst);
        let ia_prims = u64::from(prims).saturating_mul(inst);
        let add = |a: &mut u64, v: u64| *a = a.saturating_add(v);
        add(&mut self.ia_vertices, ia_vertices);
        add(&mut self.ia_primitives, ia_prims);
        add(&mut self.vs_invocations, ia_vertices);
        let tess = d.hull && matches!(topo, Some(Topology::Patch(_)));
        if tess {
            add(&mut self.hs_invocations, ia_prims);
        }
        // tessellated output is only known on the GPU: each patch gives at least one
        // primitive unless culled, so the patches are a lower bound (for the geometry stage
        // behind it too)
        let reaching = match d.gs {
            Some(gs) => {
                let inv = ia_prims.saturating_mul(u64::from(gs.instances.max(1)));
                let out = inv.saturating_mul(u64::from(gs.fixed.unwrap_or(1)));
                add(&mut self.gs_invocations, inv);
                add(&mut self.gs_primitives, out);
                out
            }
            None => ia_prims,
        };
        if d.rasterize {
            add(&mut self.c_invocations, reaching);
            add(&mut self.c_primitives, reaching);
        }
    }

    /// Adds one Dispatch of `groups` thread groups of `threads` threads each (0: unknown).
    pub fn add_dispatch(&mut self, groups: [u32; 3], threads: u32) {
        let n = groups
            .iter()
            .fold(u64::from(threads), |a, &g| a.saturating_mul(u64::from(g)));
        self.cs_invocations = self.cs_invocations.saturating_add(n);
    }
}

/// What the statistics need of a geometry, stream-output or compute object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageShape {
    pub gs: Option<GsShape>,
    /// Compute: threads per group (0: unknown).
    pub threads: u32,
    /// A stream-output object with no rasterized stream: false.
    pub rasterize: bool,
}

/// The shape of a compute or geometry shader's bytecode, parsed only with the switch on (None
/// otherwise, and for other stages or malformed bytecode). Called by Create*Shader before it
/// takes the recorder's lock, so a streaming thread's parse never stalls the render thread.
pub fn shape_of(dxbc: &[u8]) -> Option<StageShape> {
    if !switch() {
        return None;
    }
    if let Some(threads) = compute_threads(dxbc) {
        return Some(StageShape {
            gs: None,
            threads,
            rasterize: true,
        });
    }
    geometry_shape(dxbc).map(|g| StageShape {
        gs: Some(g),
        threads: 0,
        rasterize: true,
    })
}

/// Logged once at the first statistics result: which fields are estimates or zero.
pub const FIELD_NOTE: &str = "pipeline statistics (VMMATE_D3D11_QUERIES=1) are counted on the CPU: IAVertices, HSInvocations and CSInvocations exact; IAPrimitives exact (upper bound for indexed strips); VSInvocations exact for non-indexed draws, an upper bound for indexed ones; GSInvocations, GSPrimitives, CInvocations and CPrimitives estimates (lower bounds under tessellation); DSInvocations and PSInvocations 0 (GPU-only); indirect draws and dispatches not counted";

/// What the statistics need of a geometry shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GsShape {
    /// dcl_gs_instances (1 without).
    pub instances: u32,
    /// Primitives per invocation when fixed (vmmate-dxbc `gs::fixed_primitives`).
    pub fixed: Option<u32>,
}

/// One draw as the statistics see it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawShape {
    /// Vertices (Draw) or indices (DrawIndexed) per instance.
    pub count: u32,
    pub instances: u32,
    /// `D3D11_PRIMITIVE_TOPOLOGY`.
    pub topology: u32,
    /// The bound geometry stage (None: none bound, or its shape is unknown).
    pub gs: Option<GsShape>,
    /// A hull shader is bound.
    pub hull: bool,
    /// Primitives reach the rasterizer (false: stream output with no rasterized stream).
    pub rasterize: bool,
}

/// A primitive topology of the input assembler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topology {
    PointList,
    LineList,
    LineStrip,
    TriangleList,
    TriangleStrip,
    LineListAdj,
    LineStripAdj,
    TriangleListAdj,
    TriangleStripAdj,
    /// N-control-point patch list (1..=32).
    Patch(u32),
}

impl Topology {
    /// From `D3D11_PRIMITIVE_TOPOLOGY` (None: undefined or unknown).
    pub fn from_d3d(t: u32) -> Option<Topology> {
        Some(match t {
            1 => Topology::PointList,
            2 => Topology::LineList,
            3 => Topology::LineStrip,
            4 => Topology::TriangleList,
            5 => Topology::TriangleStrip,
            10 => Topology::LineListAdj,
            11 => Topology::LineStripAdj,
            12 => Topology::TriangleListAdj,
            13 => Topology::TriangleStripAdj,
            33..=64 => Topology::Patch(t - 32),
            _ => return None,
        })
    }

    /// Primitives (patches) in `count` vertices of one instance.
    pub fn primitives(self, count: u32) -> u32 {
        match self {
            Topology::PointList => count,
            Topology::LineList => count / 2,
            Topology::LineStrip => count.saturating_sub(1),
            Topology::TriangleList => count / 3,
            Topology::TriangleStrip => count.saturating_sub(2),
            Topology::LineListAdj => count / 4,
            Topology::LineStripAdj => count.saturating_sub(3),
            Topology::TriangleListAdj => count / 6,
            // 2n + 4 vertices for n triangles
            Topology::TriangleStripAdj => count.saturating_sub(4) / 2,
            Topology::Patch(n) => count / n.max(1),
        }
    }
}

/// Threads per group of a compute shader (dcl_thread_group x * y * z, saturating), None
/// when the bytecode is not a compute shader with that declaration. Uses vmmate-dxbc's
/// container parser and instruction decoder (fuzzed: fuzz/fuzz_targets/dxbc_container.rs,
/// dxbc_decode.rs).
pub fn compute_threads(dxbc: &[u8]) -> Option<u32> {
    let c = vmmate_dxbc::Container::parse(dxbc).ok()?;
    let program = c.program()?;
    if vmmate_dxbc::program_header(program)?.kind != vmmate_dxbc::ShaderKind::Compute {
        return None;
    }
    let decl = vmmate_dxbc::program::decode(program)
        .ok()?
        .into_iter()
        .find(|i| i.op.name == "dcl_thread_group")?;
    let xyz = decl.raw.get(..3)?;
    Some(xyz.iter().fold(1u32, |a, &v| a.saturating_mul(v)))
}

/// The statistics' view of a geometry shader's bytecode (None: not one, or malformed).
pub fn geometry_shape(dxbc: &[u8]) -> Option<GsShape> {
    let info = vmmate_dxbc::msl::gs::gs_info(dxbc).ok()?;
    Some(GsShape {
        instances: info.instances.max(1),
        fixed: vmmate_dxbc::msl::gs::fixed_primitives(dxbc).ok().flatten(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(count: u32, instances: u32, topology: u32) -> DrawShape {
        DrawShape {
            count,
            instances,
            topology,
            rasterize: true,
            ..Default::default()
        }
    }

    /// FL1: the switch is on by default; `0` is the kill switch.
    #[test]
    fn queries_are_on_by_default() {
        assert!(switch_on(None));
        assert!(switch_on(Some("1")));
        assert!(!switch_on(Some("0")));
    }

    #[test]
    fn triangle_list_counts_exactly() {
        let mut s = PipeStats::default();
        s.add_draw(&draw(36, 2, 4));
        assert_eq!(s.ia_vertices, 72);
        assert_eq!(s.ia_primitives, 24);
        assert_eq!(s.vs_invocations, 72);
        assert_eq!((s.c_invocations, s.c_primitives), (24, 24));
        assert_eq!(
            (s.gs_invocations, s.hs_invocations, s.ps_invocations),
            (0, 0, 0)
        );
    }

    #[test]
    fn topologies_count_primitives_like_d3d() {
        let cases = [
            (1, 7, 7),
            (2, 7, 3),
            (3, 7, 6),
            (3, 0, 0),
            (4, 8, 2),
            (5, 8, 6),
            (5, 1, 0),
            (10, 9, 2),
            (11, 6, 3),
            (12, 13, 2),
            (13, 10, 3),
            (13, 5, 0),
            (35, 10, 3),
            (64, 64, 2),
            (0, 9, 0),
            (6, 9, 0),
            (65, 9, 0),
        ];
        for (t, n, want) in cases {
            let mut s = PipeStats::default();
            s.add_draw(&draw(n, 1, t));
            assert_eq!(s.ia_primitives, want, "topology {t}, {n} vertices");
        }
    }

    #[test]
    fn geometry_stage_multiplies_and_tessellation_bounds() {
        let mut s = PipeStats::default();
        let mut d = draw(30, 1, 4);
        d.gs = Some(GsShape {
            instances: 2,
            fixed: Some(4),
        });
        s.add_draw(&d);
        assert_eq!((s.gs_invocations, s.gs_primitives), (20, 80));
        assert_eq!(s.c_invocations, 80);
        let mut t = PipeStats::default();
        let mut d = draw(30, 2, 35);
        d.hull = true;
        t.add_draw(&d);
        assert_eq!(
            (t.ia_primitives, t.hs_invocations, t.ds_invocations),
            (20, 20, 0)
        );
        assert_eq!(t.c_invocations, 20);
        let mut tg = PipeStats::default();
        d.gs = Some(GsShape {
            instances: 2,
            fixed: Some(3),
        });
        tg.add_draw(&d);
        assert_eq!(
            (tg.gs_invocations, tg.gs_primitives),
            (40, 120),
            "lower bounds"
        );
        let mut off = PipeStats::default();
        let mut d = draw(30, 1, 4);
        d.rasterize = false;
        off.add_draw(&d);
        assert_eq!((off.ia_primitives, off.c_invocations), (10, 0));
    }

    #[test]
    fn dispatch_counts_threads_and_saturates() {
        let mut s = PipeStats::default();
        s.add_dispatch([4, 2, 1], 64);
        assert_eq!(s.cs_invocations, 512);
        s.add_dispatch([u32::MAX, u32::MAX, u32::MAX], u32::MAX);
        assert_eq!(s.cs_invocations, u64::MAX);
        let mut big = PipeStats::default();
        big.add_draw(&draw(u32::MAX, u32::MAX, 1));
        big.add_draw(&draw(u32::MAX, u32::MAX, 1));
        assert_eq!(big.ia_vertices, u64::MAX);
    }

    #[test]
    fn delta_and_layout() {
        let mut a = PipeStats::default();
        a.add_draw(&draw(3, 1, 4));
        let b = a;
        a.add_draw(&draw(6, 1, 4));
        a.add_dispatch([1, 1, 1], 8);
        let d = a.since(&b);
        assert_eq!(
            (d.ia_vertices, d.ia_primitives, d.cs_invocations),
            (6, 2, 8)
        );
        let mut out = [0xffu8; SIZE];
        d.write_le(&mut out);
        assert_eq!(out[..8], 6u64.to_le_bytes());
        assert_eq!(out[8..16], 2u64.to_le_bytes());
        assert_eq!(out[80..88], 8u64.to_le_bytes());
        let mut short = [0u8; 12];
        d.write_le(&mut short);
        assert_eq!(short[..8], 6u64.to_le_bytes());
        // a snapshot ahead of the totals (never: totals only grow) clamps at 0
        assert_eq!(b.since(&a).ia_vertices, 0);
    }

    /// cs_5_0 with dcl_thread_group(x, y, z).
    pub(crate) fn cs(group: [u32; 3]) -> Vec<u8> {
        use vmmate_dxbc::asm::*;
        let mut a = Asm::new(vmmate_dxbc::ShaderKind::Compute, 5, 0);
        a.full("dcl_thread_group", 0, &[], &[], &group);
        a.ins("ret", &[]);
        shader(&[], &[], &a)
    }

    /// gs_5_0: triangle in, triangle strip out, `instances` instances, three emits and a cut
    /// (one fixed primitive per invocation).
    pub(crate) fn gs(instances: u32) -> Vec<u8> {
        use vmmate_dxbc::asm::*;
        use vmmate_dxbc::opcodes::reg;
        let io = [Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)];
        let mut a = Asm::new(vmmate_dxbc::ShaderKind::Geometry, 5, 0);
        a.insc("dcl_gs_input_primitive", 3, &[])
            .insc("dcl_gs_output_primitive_topology", 5, &[])
            .full("dcl_max_output_vertex_count", 0, &[], &[], &[3]);
        if instances > 1 {
            a.full("dcl_gs_instance_count", 0, &[], &[], &[instances]);
        }
        for i in 0..3 {
            a.ins(
                "mov",
                &[
                    Opnd::dst(reg::OUTPUT, &[0], "xyzw"),
                    Opnd::src(reg::INPUT, &[i, 0], "xyzw"),
                ],
            )
            .ins("emit", &[]);
        }
        a.ins("cut", &[]).ins("ret", &[]);
        shader(&io, &io, &a)
    }

    #[test]
    fn shader_shapes_from_bytecode() {
        assert_eq!(compute_threads(&cs([8, 4, 2])), Some(64));
        assert_eq!(
            compute_threads(&cs([1024, 1024, 64])),
            Some(1024 * 1024 * 64)
        );
        assert_eq!(compute_threads(&gs(1)), None);
        assert_eq!(
            geometry_shape(&gs(4)),
            Some(GsShape {
                instances: 4,
                fixed: Some(1)
            })
        );
        assert_eq!(geometry_shape(&gs(1)).map(|g| g.instances), Some(1));
        assert_eq!(geometry_shape(&cs([1, 1, 1])), None);
        assert_eq!(compute_threads(b"DXBC"), None);
        assert_eq!(geometry_shape(&[0u8; 64]), None);
        {
            let _s = TestSwitch::on();
            assert_eq!(shape_of(&cs([2, 2, 2])).map(|s| s.threads), Some(8));
            assert_eq!(
                shape_of(&gs(3)).and_then(|s| s.gs).map(|g| g.instances),
                Some(3)
            );
        }
        let _off = TestSwitch::off();
        assert_eq!(
            shape_of(&cs([2, 2, 2])),
            None,
            "no parse with the switch off"
        );
    }

    /// The recorder's side: shapes taken at shader creation while the switch is on, counting
    /// from the first snapshot, geometry, stream-output and compute objects.
    #[test]
    fn recorder_counts_draws_and_dispatches() {
        use vmmate_gpucmd::cmd::ShaderStage;
        let mut r = crate::recorder::Recorder::new_host().expect("recorder");
        let drain = r.drain_kick().expect("drain");
        r.set_kick(drain);
        r.set_queries(true);
        let _s = TestSwitch::on();
        let (gs_code, cs_code) = (gs(2), cs([8, 4, 1]));
        let gs = r.create_shader(ShaderStage::Geometry, &gs_code);
        r.note_shape(gs, shape_of(&gs_code));
        let cs = r.create_shader(ShaderStage::Compute, &cs_code);
        r.note_shape(cs, shape_of(&cs_code));
        let so = r.create_stream_output(
            gs,
            false,
            [16, 0, 0, 0],
            &[],
            crate::recorder::SoInfo::default(),
        );
        r.set_topology(4);
        r.draw(30, 1, 0, 0); // before any snapshot: not counted
        let begin = r.pipe_stats();
        assert_eq!(begin, PipeStats::default());
        r.draw(30, 2, 0, 0);
        r.set_shader(ShaderStage::Geometry, gs);
        r.draw_indexed(3, 1, 0, 0, 0);
        r.set_shader(ShaderStage::Geometry, so);
        r.draw(3, 1, 0, 0);
        r.set_shader(ShaderStage::Geometry, 0);
        r.set_shader(ShaderStage::Compute, cs);
        r.dispatch(4, 2, 1);
        r.dispatch(0, 1, 1); // runs nothing
        let d = r.pipe_stats().since(&begin);
        assert_eq!((d.ia_vertices, d.ia_primitives), (66, 22));
        assert_eq!((d.gs_invocations, d.gs_primitives), (4, 4));
        // 20 plain + 2 through the GS; the stream-output object rasterizes nothing
        assert_eq!(d.c_invocations, 22);
        assert_eq!(d.cs_invocations, 4 * 2 * 32);
        r.destroy(cs);
        let before = r.pipe_stats();
        r.dispatch(1, 1, 1);
        assert_eq!(
            r.pipe_stats().since(&before).cs_invocations,
            0,
            "shape gone with the object"
        );
        // the submitted mirror follows each submission
        let cell = r.submitted_cell();
        r.flush();
        assert_eq!(
            cell.load(std::sync::atomic::Ordering::Acquire),
            r.submitted_fence()
        );
    }

    #[test]
    fn recorder_without_the_switch_keeps_no_shapes() {
        use vmmate_gpucmd::cmd::ShaderStage;
        let mut r = crate::recorder::Recorder::new_host().expect("recorder");
        let drain = r.drain_kick().expect("drain");
        r.set_kick(drain);
        r.set_queries(false);
        let code = cs([8, 4, 1]);
        let cs = r.create_shader(ShaderStage::Compute, &code);
        r.note_shape(
            cs,
            Some(StageShape {
                gs: None,
                threads: 32,
                rasterize: true,
            }),
        );
        r.set_shader(ShaderStage::Compute, cs);
        let begin = r.pipe_stats();
        r.dispatch(2, 1, 1);
        assert_eq!(r.pipe_stats().since(&begin).cs_invocations, 0);
    }

    /// Randomized counts and mutated shaders (a crate-local fuzz pass: test builds check
    /// overflow, and the i686 build runs it with a 32-bit usize). Mutated shaders get
    /// their checksum fixed so the decoders, not the container check, sees them.
    #[test]
    fn fuzz_accounting_and_shapes() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut s = PipeStats::default();
        for _ in 0..200_000 {
            let r = next();
            let pick = |v: u64| match v % 4 {
                0 => 0,
                1 => u32::MAX,
                _ => (v >> 8) as u32 % 4096,
            };
            let d = DrawShape {
                count: pick(r),
                instances: pick(r >> 16),
                topology: (r >> 32) as u32 % 70,
                gs: (r & 1 == 0).then_some(GsShape {
                    instances: pick(r >> 20),
                    fixed: (r & 2 == 0).then_some(pick(r >> 24)),
                }),
                hull: r & 4 == 0,
                rasterize: r & 8 == 0,
            };
            let before = s;
            s.add_draw(&d);
            assert!(s.ia_vertices >= before.ia_vertices);
            s.add_dispatch([pick(r >> 3), pick(r >> 5), pick(r >> 7)], pick(r >> 9));
            let mut out = vec![0u8; (r % 100) as usize];
            s.since(&before).write_le(&mut out);
        }
        let seeds = [cs([8, 8, 1]), cs([0, 7, 9]), gs(1), gs(32)];
        for _ in 0..20_000 {
            let mut b = seeds[(next() % seeds.len() as u64) as usize].clone();
            if b.len() <= 40 {
                continue;
            }
            for _ in 0..1 + next() % 8 {
                let at = 32 + (next() % (b.len() as u64 - 32)) as usize;
                b[at] = next() as u8;
            }
            let sum = vmmate_dxbc::checksum::dxbc(&b[20..]);
            b[4..20].copy_from_slice(&sum);
            let _ = compute_threads(&b);
            let _ = geometry_shape(&b);
        }
    }
}
