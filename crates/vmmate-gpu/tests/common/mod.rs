//! Shared test helpers: hand-assembled SM4 DXBC (copied from vmmate-metal's
//! tests/translated_draw.rs), an in-process ring + executor rig, and a canned frame.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

use std::sync::{Arc, Mutex};
use vmmate_gpu::{ExecError, Executor, Stats};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Command, Consumer, Data, List, OwnedRing, Producer};

/// (semantic, semantic index, system value, register, mask)
type Sig<'a> = &'a [(&'a str, u32, u32, u32, u8)];

pub fn signature(elems: Sig<'_>) -> Vec<u8> {
    let mut w: Vec<u32> = vec![elems.len() as u32, 8];
    let mut names = Vec::new();
    let names_base = 8 + 24 * elems.len();
    for &(name, index, sv, reg, mask) in elems {
        let off = (names_base + names.len()) as u32;
        w.extend([
            off,
            index,
            sv,
            3,
            reg,
            u32::from(mask) | (u32::from(mask) << 8),
        ]);
        names.extend_from_slice(name.as_bytes());
        names.push(0);
    }
    while names.len() % 4 != 0 {
        names.push(0xab);
    }
    let mut out: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    out.extend(names);
    out
}

pub fn program(mut words: Vec<u32>) -> Vec<u8> {
    words[1] = words.len() as u32;
    words.iter().flat_map(|x| x.to_le_bytes()).collect()
}

pub fn container(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let header = 32 + 4 * chunks.len();
    let mut out = vec![0u8; header];
    out[0..4].copy_from_slice(b"DXBC");
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[28..32].copy_from_slice(&(chunks.len() as u32).to_le_bytes());
    for (i, (tag, data)) in chunks.iter().enumerate() {
        let off = out.len() as u32;
        out[32 + 4 * i..36 + 4 * i].copy_from_slice(&off.to_le_bytes());
        out.extend_from_slice(*tag);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    let total = out.len() as u32;
    out[24..28].copy_from_slice(&total.to_le_bytes());
    let sum = vmmate_dxbc::checksum::dxbc(&out[20..]);
    out[4..20].copy_from_slice(&sum);
    out
}

pub const SV_POSITION: u32 = 1;
pub const SV_TARGET: u32 = 64;

/// vs_4_0: o0 = float4(v0.xy, 0, 1); o1 = v1 * cb0[0]
pub fn vertex_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0001_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, 1,
        0x0500_0036, 0x0010_2032, 0, 0x0010_1046, 0,
        0x0800_0036, 0x0010_20c2, 0, 0x0000_4e46, 0, 0, 0, 0x3f80_0000,
        0x0800_0038, 0x0010_20f2, 1, 0x0010_1e46, 1, 0x0020_8e46, 0, 0,
        0x0100_003e,
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[("POSITION", 0, 0, 0, 0x3), ("COLOR", 0, 0, 1, 0xf)]),
        ),
        (
            b"OSGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"SHDR", prog),
    ])
}

/// ps_4_0: o0 = v1 + cb0[0]
pub fn pixel_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, 1,
        0x0800_0000, 0x0010_20f2, 0, 0x0010_1e46, 1, 0x0020_8e46, 0, 0,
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

/// vs_4_0: o0 = float4(v0.xyz, 1); o1 = v1 (POSITION is a float3: depth comes from z)
pub fn depth_vertex_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0001_0040, 0,
        0x0500_0036, 0x0010_2072, 0, 0x0010_1246, 0,                  // mov o0.xyz, v0.xyz
        0x0800_0036, 0x0010_2082, 0, 0x0000_4e46, 0, 0, 0, 0x3f80_0000, // mov o0.w, l(1)
        0x0500_0036, 0x0010_20f2, 1, 0x0010_1e46, 1,                  // mov o1, v1
        0x0100_003e,
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[("POSITION", 0, 0, 0, 0x7), ("COLOR", 0, 0, 1, 0xf)]),
        ),
        (
            b"OSGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"SHDR", prog),
    ])
}

pub static ELEMENTS3: [InputElement<'static>; 2] = [
    InputElement {
        semantic: b"POSITION",
        semantic_index: 0,
        format: 6, // R32G32B32_FLOAT
        input_slot: 0,
        aligned_byte_offset: 0,
        per_instance: false,
        instance_step_rate: 0,
    },
    InputElement {
        semantic: b"COLOR",
        semantic_index: 0,
        format: DXGI_R32G32B32A32_FLOAT,
        input_slot: 0,
        aligned_byte_offset: u32::MAX, // -> 12
        per_instance: false,
        instance_step_rate: 0,
    },
];

/// ps_4_0: o0 = t0.sample(s0, v1.xy)
pub fn sampling_pixel_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0300_005a, 0x0010_6000, 0,                       // dcl_sampler s0
        0x0400_1858, 0x0010_7000, 0, 0x0000_5555,          // dcl_resource_texture2d t0
        0x0900_0045, 0x0010_20f2, 0, 0x0010_1046, 1,       // sample o0, v1.xyxx,
        0x0010_7e46, 0, 0x0010_6000, 0,                    //   t0.xyzw, s0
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

/// ps_4_0: o0 = t0.ld(0) with t0 a Buffer<float4>.
pub fn buffer_load_pixel_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_0858, 0x0010_7000, 0, 0x0000_5555,     // dcl_resource_buffer (float) t0
        0x0a00_002d, 0x0010_20f2, 0,                  // ld o0.xyzw,
        0x0000_4002, 0, 0, 0, 0,                      //   l(0, 0, 0, 0),
        0x0010_7e46, 0,                               //   t0.xyzw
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

/// ps_4_0: o0 = t0.sample_c(s0 [comparison], v1.xy, v1.z) (a depth comparison)
pub fn compare_pixel_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0300_085a, 0x0010_6000, 0,                  // dcl_sampler s0, mode_comparison
        0x0400_1858, 0x0010_7000, 0, 0x0000_5555,     // dcl_resource_texture2d t0
        0x0b00_0046, 0x0010_20f2, 0, 0x0010_1046, 1,  // sample_c o0, v1.xyxx,
        0x0010_7006, 0, 0x0010_6000, 0,               //   t0.xxxx, s0,
        0x0010_102a, 1,                               //   v1.z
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

/// ps_4_0 like `pixel_shader` but declaring cb0 with `vec4s` float4s (reads cb0[0]).
pub fn pixel_shader_with_cb_size(vec4s: u32) -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, vec4s,
        0x0800_0000, 0x0010_20f2, 0, 0x0010_1e46, 1, 0x0020_8e46, 0, 0,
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

/// ps_4_0 with `ops` dependent MADs on literals derived from `seed` (distinct seeds give
/// distinct bytecode and MSL: Metal's compiler cache cannot serve them). Output:
/// r0 = v1; ops x (r0 = r0 * l(k) + v1); o0 = r0.
pub fn heavy_pixel_shader(seed: u32, ops: usize) -> Vec<u8> {
    let mut w = vec![
        0x0000_0040,
        0,
        0x0200_0068,
        1, // dcl_temps 1
        0x0500_0036,
        0x0010_00f2,
        0,
        0x0010_1e46,
        1, // mov r0, v1
    ];
    for i in 0..ops as u32 {
        let k = |j: u32| {
            (0.5f32 + ((seed.wrapping_mul(31).wrapping_add(i * 4 + j)) % 1000) as f32 / 4000.0)
                .to_bits()
        };
        w.extend([
            0x0c00_0032,
            0x0010_00f2,
            0,
            0x0010_0e46,
            0,
            0x0000_4e46,
            k(0),
            k(1),
            k(2),
            k(3),
            0x0010_1e46,
            1,
        ]);
    }
    w.extend([0x0500_0036, 0x0010_20f2, 0, 0x0010_0e46, 0, 0x0100_003e]);
    container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (b"SHDR", program(w)),
    ])
}

/// D3D11_SAMPLER_DESC with one address mode for u, v, w and LOD 0..FLT_MAX.
pub fn sampler_desc(filter: u32, address: u32) -> SamplerDesc {
    SamplerDesc {
        filter,
        address: [address; 3],
        max_anisotropy: 1,
        comparison: 1,
        max_lod: f32::MAX,
        ..Default::default()
    }
}

pub fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// A recorded Present.
pub struct Presented {
    pub hwnd: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Presented {
    /// BGRA of pixel (x, y).
    pub fn px(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        self.pixels[i..i + 4].try_into().unwrap()
    }
}

/// What [`Rig::with_capacity`] sets on the executors this thread makes, before any object
/// exists ([`prewarms_at_first_draw_with_the_pool`]).
struct ExecSetup {
    record: Option<std::path::PathBuf>,
    seed: Option<vmmate_gpucmd::manifest::Manifest>,
    xlate_pool: bool,
    xlate_delay: Option<std::time::Duration>,
}

thread_local! {
    static EXEC_SETUP: std::cell::RefCell<Option<ExecSetup>> = const { std::cell::RefCell::new(None) };
}

/// The pipelines `draw` builds, recorded in one run (a rig from `make`) and prewarmed from
/// that manifest in the next, with shaders translated on the xlate pool (`VMMATE_XLATE_POOL=1`):
/// each is built while nothing drives the executor (the app between its loading and its first
/// frame), and the first draw takes it, building and waiting for nothing. In the second run every
/// pool translation first sleeps 1 s, so each is surely still running when the drain that created
/// it ends: a prewarm that only hears of translations inside a drain never builds and fails here.
pub fn prewarms_at_first_draw_with_the_pool(
    name: &str,
    make: &dyn Fn() -> Rig,
    draw: &dyn Fn(&mut Rig),
) {
    use std::time::{Duration, Instant};
    let dir = std::env::temp_dir().join(format!("vmmate-poolwarm-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let made = |setup: ExecSetup| {
        EXEC_SETUP.set(Some(setup));
        let rig = make();
        EXEC_SETUP.set(None);
        rig
    };
    let mut a = made(ExecSetup {
        record: Some(dir.clone()),
        seed: None,
        xlate_pool: true,
        xlate_delay: None,
    });
    draw(&mut a);
    assert_eq!(a.take_errors(), vec![]);
    a.exec.flush_pipeline_manifest();
    let mut seed = vmmate_gpucmd::manifest::Manifest::default();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let m = vmmate_gpucmd::manifest::Manifest::parse(&std::fs::read(e.path()).unwrap());
        seed.merge(&m.unwrap());
    }
    assert!(!seed.pipelines.is_empty(), "nothing recorded");
    let jobs = a.stats().xlate_jobs;

    let mut b = made(ExecSetup {
        record: None,
        seed: Some(seed),
        xlate_pool: true,
        xlate_delay: Some(Duration::from_secs(1)),
    });
    let s = b.stats();
    assert!(s.xlate_jobs > jobs, "translated on the pool: {s:?}");
    assert!(s.prewarm_entries >= 1, "{s:?}");
    let t = Instant::now();
    while b.stats().prewarm_built < s.prewarm_entries && t.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let s = b.stats();
    assert_eq!(
        s.prewarm_built, s.prewarm_entries,
        "built with nothing driving the executor: {s:?}"
    );
    draw(&mut b);
    assert_eq!(b.take_errors(), vec![]);
    let s = b.stats();
    assert!(
        s.prewarm_ready >= 1
            && (
                s.prewarm_waited,
                s.pipelines_built,
                s.prewarm_translate_timeouts
            ) == (0, 0, 0),
        "{s:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Waits (at most 30 s) until `n` distinct shaders are translated: with the xlate pool on
/// (`VMMATE_XLATE_POOL`) a translation is counted when its worker finishes, which may be after
/// the drain that created it.
pub fn wait_translated(rig: &Rig, n: u64) {
    let t = std::time::Instant::now();
    while rig.stats().shaders_compiled < n && t.elapsed() < std::time::Duration::from_secs(30) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Producer + consumer on one in-process ring, an executor, and recorded output.
pub struct Rig {
    pub p: Producer,
    pub c: Consumer,
    pub exec: Executor,
    pub frames: Vec<Presented>,
    pub errors: Arc<Mutex<Vec<ExecError>>>,
    pub heap: Vec<u8>,
    pub ring: OwnedRing,
}

impl Rig {
    pub fn new() -> Rig {
        Rig::with_capacity(1 << 20)
    }

    /// The compile path before the all-on build: no start-up pipelines, compile lookahead or
    /// create-ahead, create-time compiles (idle lane or library lane) or translation pool (each on
    /// by default since then, docs/release/all-on-switches.md), so a draw builds its own pipeline
    /// and a CreateShader translates inline. Call it before the first object is created.
    pub fn classic_compile(&mut self) {
        self.exec.set_startup_pipelines(false);
        self.exec.set_compile_lookahead(false);
        self.exec.set_create_ahead(false);
        self.exec.set_prewarm_create(false);
        self.exec.set_cold_compile(false);
        self.exec.set_xlate_pool(false);
    }

    pub fn with_capacity(cap: usize) -> Rig {
        let mut ring = OwnedRing::new(cap).unwrap();
        // SAFETY: the ring's heap memory outlives both ends (owned by the Rig; moving the
        // OwnedRing does not move its allocation).
        let p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above.
        let c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        let mut exec = Executor::system_default().expect("Metal device");
        let errors = Arc::new(Mutex::new(Vec::new()));
        let sink = errors.clone();
        exec.set_error_hook(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
        EXEC_SETUP.with_borrow(|s| {
            if let Some(s) = s {
                exec.set_xlate_pool(s.xlate_pool);
                if let Some(d) = s.xlate_delay {
                    exec.set_xlate_pool_delay(d);
                }
                exec.set_pipeline_manifest(s.record.as_deref(), s.seed.as_ref());
            }
        });
        Rig {
            p,
            c,
            exec,
            frames: Vec::new(),
            errors,
            heap: Vec::new(),
            ring,
        }
    }

    pub fn push<C: Command>(&mut self, cmds: &[C]) {
        for c in cmds {
            self.p.try_push(c).expect("ring has room");
        }
    }

    /// Commit and drain everything; returns the number of commands executed.
    pub fn run(&mut self) -> u64 {
        self.p.commit();
        let frames = &mut self.frames;
        self.exec
            .drain_mut(&mut self.c, &mut self.heap, &mut |f| {
                frames.push(Presented {
                    hwnd: f.hwnd,
                    width: f.width,
                    height: f.height,
                    pixels: f.pixels.to_vec(),
                })
            })
            .expect("no ring error")
    }

    pub fn exec_cmds<C: Command>(&mut self, cmds: &[C]) -> u64 {
        self.push(cmds);
        self.run()
    }

    pub fn take_errors(&self) -> Vec<ExecError> {
        std::mem::take(&mut *self.errors.lock().unwrap())
    }

    pub fn stats(&self) -> Stats {
        self.exec.stats()
    }
}

// Object ids of the canned scene.
pub const VB: u32 = 1;
pub const VS: u32 = 2;
pub const PS: u32 = 3;
pub const LAYOUT: u32 = 4;
pub const RT: u32 = 5;
pub const RTV: u32 = 6;
pub const VS_CB: u32 = 7;
pub const SIZE: u32 = 16;
pub const HWND: u64 = 0x1234;

pub const DXGI_R32G32_FLOAT: u32 = 16;
pub const DXGI_R32G32B32A32_FLOAT: u32 = 2;
pub const DXGI_R8G8B8A8_UNORM: u32 = 28;
pub const DXGI_B8G8R8A8_UNORM: u32 = 87;

pub static ELEMENTS: [InputElement<'static>; 2] = [
    InputElement {
        semantic: b"POSITION",
        semantic_index: 0,
        format: DXGI_R32G32_FLOAT,
        input_slot: 0,
        aligned_byte_offset: 0,
        per_instance: false,
        instance_step_rate: 0,
    },
    InputElement {
        semantic: b"COLOR",
        semantic_index: 0,
        format: DXGI_R32G32B32A32_FLOAT,
        input_slot: 0,
        aligned_byte_offset: u32::MAX, // D3D11_APPEND_ALIGNED_ELEMENT -> 8
        per_instance: false,
        instance_step_rate: 0,
    },
];

/// One triangle around the center, clockwise on screen (D3D's default front face):
/// POSITION float2 + COLOR float4 (24-byte stride).
pub fn triangle() -> Vec<u8> {
    #[rustfmt::skip]
    // Clockwise as seen (bottom-left, top, bottom-right): D3D11's default front face.
    let v = floats(&[
        -0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
         0.0,  0.5,  0.4, 0.2, 0.5, 1.0,
         0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
    ]);
    v
}

pub fn tex_desc(format: u32, w: u32, h: u32) -> Texture2DDesc {
    Texture2DDesc {
        width: w,
        height: h,
        mip_levels: 1,
        array_size: 1,
        format,
        sample_count: 1,
        bind_flags: 0x20 | 0x8, // RENDER_TARGET | SHADER_RESOURCE
        ..Default::default()
    }
}

pub fn rtv_desc(resource: u32) -> ViewDesc {
    ViewDesc {
        resource,
        format: 0,
        dimension: 4, // TEXTURE2D (RTV and SRV)
        mip_levels: 1,
        slices: 1,
        ..Default::default()
    }
}

pub fn state() -> PipelineState {
    PipelineState {
        vs: VS,
        ps: PS,
        input_layout: LAYOUT,
        topology: 4, // TRIANGLELIST
        sample_mask: u32::MAX,
        ..Default::default()
    }
}

/// Creates the canned scene's objects: vertices, shaders, layout, an RGBA8 render
/// target + RTV, and a vertex-stage constant buffer (0.5, 1, 1, 1).
pub fn setup_cmds<'a>(
    verts: &'a [u8],
    vs: &'a [u8],
    ps: &'a [u8],
    vs_cb: &'a [u8],
    rt_format: u32,
) -> Vec<Cmd<'a>> {
    vec![
        Cmd::CreateBuffer {
            id: VB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(verts),
        },
        Cmd::CreateShader {
            id: VS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(vs),
        },
        Cmd::CreateShader {
            id: PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(ps),
        },
        Cmd::CreateInputLayout {
            id: LAYOUT,
            elements: List::Slice(&ELEMENTS),
            signature: Data::Inline(vs),
        },
        Cmd::CreateTexture2D {
            id: RT,
            desc: tex_desc(rt_format, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: RTV,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(RT),
        },
        Cmd::CreateBuffer {
            id: VS_CB,
            desc: BufferDesc {
                size: vs_cb.len() as u32,
                bind_flags: 4,
                ..Default::default()
            },
            init: Data::Inline(vs_cb),
        },
    ]
}

pub static COLORS: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 1.0, 1.0],
}];
pub static VBS: [VertexBuffer; 1] = [VertexBuffer {
    buffer: VB,
    stride: 24,
    offset: 0,
}];
pub static VIEWPORT: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: SIZE as f32,
    height: SIZE as f32,
    min_depth: 0.0,
    max_depth: 1.0,
}];

/// One frame: clear blue, draw the triangle, present RT.
/// Expected center color: (0.4, 0.2, 0.5, 1) * vs cb0 (0.5, 1, 1, 1) + ps cb0.
pub fn frame_cmds(ps_cb: &[u8]) -> Vec<Cmd<'_>> {
    vec![
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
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
            bytes: ps_cb,
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 1,
            flags: 0,
        },
    ]
}

/// A rig with the canned scene created (RGBA8 target unless given).
pub fn scene(rt_format: u32) -> Rig {
    scene_on(Rig::new(), rt_format)
}

/// [`scene`] on main's compile path ([`Rig::classic_compile`]): for tests that count the builds,
/// compiles or errors of draw time and CreateShader.
pub fn classic_scene(rt_format: u32) -> Rig {
    let mut rig = Rig::new();
    rig.classic_compile();
    scene_on(rig, rt_format)
}

fn scene_on(mut rig: Rig, rt_format: u32) -> Rig {
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    let n = rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, rt_format));
    assert_eq!(n, 7);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// Reruns `tests` (exact names in this test binary) in a child process with Metal's API
/// validation on (`MTL_DEBUG_LAYER=1`, assertions abort) and fails unless the child ran
/// with the layer enabled, passed, and logged no validation failure. The child inherits
/// the gpu-tests lock token, so it runs only when the caller holds the lock, and
/// [`vmmate_gpulock::HELD_BY_VAR`], so it does not wait for the device lock its parent holds.
pub fn passes_metal_validation(tests: &[&str]) {
    let exe = std::env::current_exe().expect("test binary");
    let out = std::process::Command::new(exe)
        .args(tests)
        .args(["--exact", "--test-threads=1", "--nocapture"])
        .env("MTL_DEBUG_LAYER", "1")
        .env(vmmate_gpulock::HELD_BY_VAR, std::process::id().to_string())
        .env("MTL_DEBUG_LAYER_ERROR_MODE", "assert")
        .env("MTL_DEBUG_LAYER_WARNING_MODE", "nslog")
        .output()
        .expect("run the test binary under Metal validation");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("Metal API Validation Enabled"),
        "the validation layer did not load:\n{text}"
    );
    assert!(
        out.status.success() && !text.contains("failed assertion"),
        "Metal API validation failed ({}):\n{text}",
        out.status
    );
    let ran = text.matches("... ok").count();
    assert_eq!(ran, tests.len(), "every test ran:\n{text}");
}
