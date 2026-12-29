//! The DXBC compute front end (stage C2): shaders built with vmmate-dxbc's assembler emit a
//! verified one-function metallib, other stages and features fall back with a reason, and the
//! local corpus (VMMATE_AIR_DXBC_CORPUS) emits or falls back without a panic or an internal
//! error. With VMMATE_AIR_LLVM_DIS_NEW set, every emitted module also goes through llvm-dis.

use std::path::{Path, PathBuf};
use vmmate_air::air::AirTarget;
use vmmate_air::bitcode::{self, BitcodeOptions};
use vmmate_air::dxbc::{self, Fallback};
use vmmate_air::metallib;
use vmmate_air::text;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::{ComponentType, MslOpt, Options, TextureKind};
use vmmate_dxbc::opcodes::reg;

fn cs(body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Compute, 5, 0);
    a.full("dcl_temps", 0, &[], &[], &[4]);
    a.full("dcl_thread_group", 0, &[], &[], &[64, 1, 1]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

fn tid(swz: &str) -> Opnd {
    Opnd::src(reg::INPUT_THREAD_ID, &[], swz)
}

fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}

fn imm(v: u32) -> Opnd {
    Opnd::imm1(v)
}

fn uav_raw(a: &mut Asm, n: u32) {
    a.ins(
        "dcl_unordered_access_view_raw",
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n])],
    );
}

/// The executor's default MSL options (every VMMATE_MSL_OPT switch on).
fn exec_opts() -> Options {
    Options {
        msl: MslOpt::ALL,
        ..Default::default()
    }
}

/// aoffimmi extended token.
fn offset(u: i32, v: i32, w: i32) -> u32 {
    1 | ((u as u32 & 0xf) << 9) | ((v as u32 & 0xf) << 13) | ((w as u32 & 0xf) << 17)
}

fn dcl(a: &mut Asm, name: &str, controls: u32, op: Opnd, raw: &[u32]) {
    a.full(name, controls, &[], &[op], raw);
}

fn llvm_dis() -> Option<PathBuf> {
    std::env::var_os("VMMATE_AIR_LLVM_DIS_NEW").map(PathBuf::from)
}

fn check_with_llvm(name: &str, bytes: &[u8], opts: Options) {
    let Some(tool) = llvm_dis() else {
        return;
    };
    let (m, _) = dxbc::air_module(bytes, opts, &AirTarget::default()).unwrap();
    let bc = bitcode::write(
        &m,
        &BitcodeOptions {
            darwin_wrapper: false,
            ..Default::default()
        },
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("air-dxbc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join(format!("{name}.bc"));
    std::fs::write(&f, bc).unwrap();
    let out = std::process::Command::new(&tool)
        .arg(&f)
        .arg("-o")
        .arg("/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{name}: llvm-dis: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_file(&f);
}

fn emits(name: &str, bytes: &[u8]) {
    emits_with(name, bytes, Default::default());
}

/// Emits with opts; returns the module's text.
fn emits_with(name: &str, bytes: &[u8], opts: Options) -> String {
    let s = dxbc::translate(bytes, opts, &AirTarget::default())
        .unwrap_or_else(|e| panic!("{name}: {e:?}"));
    let p = metallib::parse(&s.metallib).unwrap();
    assert_eq!(p.functions.len(), 1);
    assert_eq!(p.functions[0].name, s.msl.entry);
    let msl = vmmate_dxbc::msl::translate_with(bytes, opts).unwrap();
    let again = dxbc::translate_msl(bytes, msl, &AirTarget::default()).unwrap();
    assert_eq!(
        again.metallib, s.metallib,
        "{name}: translate_msl differs from translate"
    );
    check_with_llvm(name, bytes, opts);
    let (m, _) = dxbc::air_module(bytes, opts, &AirTarget::default()).unwrap();
    text::print(&m)
}

#[test]
fn loops_branches_and_raw_stores_emit() {
    let bytes = cs(|a| {
        uav_raw(a, 0);
        a.ins("mov", &[r(0, "x"), imm(0)])
            .ins("mov", &[r(1, "x"), imm(0)])
            .ins("loop", &[])
            .ins("uge", &[r(2, "x"), x(1), imm(10)])
            .insc("breakc", 0x80, &[x(2)])
            .ins("iadd", &[r(0, "x"), x(0), x(1)])
            .ins("iadd", &[r(1, "x"), x(1), imm(1)])
            .ins("endloop", &[])
            .ins("and", &[r(2, "x"), tid("x"), imm(1)])
            .insc("if", 0x80, &[x(2)])
            .ins("utof", &[r(3, "x"), x(0)])
            .ins("mul", &[r(3, "x"), x(3), Opnd::immf([2.0; 4])])
            .ins("ftou", &[r(0, "x"), x(3)])
            .ins("else", &[])
            .ins("iadd", &[r(0, "x"), x(0), imm(1)])
            .ins("endif", &[])
            .ins("ishl", &[r(1, "x"), tid("x"), imm(2)])
            .ins("store_raw", &[u(0, "x"), x(1), x(0)]);
    });
    emits("loops", &bytes);
}

#[test]
fn tgsm_barrier_and_atomics_emit() {
    let bytes = cs(|a| {
        uav_raw(a, 0);
        a.full(
            "dcl_thread_group_shared_memory_raw",
            0,
            &[],
            &[Opnd::bare(reg::THREAD_GROUP_SHARED_MEMORY, &[0])],
            &[256],
        );
        a.ins("ishl", &[r(0, "x"), tid("x"), imm(2)])
            .ins("store_raw", &[g(0, "x"), x(0), tid("x")])
            .insc("sync", 3, &[])
            .ins(
                "ld_raw",
                &[
                    r(1, "x"),
                    x(0),
                    Opnd::src(reg::THREAD_GROUP_SHARED_MEMORY, &[0], "xxxx"),
                ],
            )
            .ins("imm_atomic_iadd", &[r(2, "x"), u(0, "x"), imm(0), x(1)])
            .ins("store_raw", &[u(0, "x"), x(0), x(2)]);
    });
    emits("tgsm", &bytes);
}

#[test]
fn immediate_constant_buffer_emits() {
    let bytes = cs(|a| {
        uav_raw(a, 0);
        a.icb(&[1, 2, 3, 4, 5, 6, 7, 8]);
        a.ins("and", &[r(0, "x"), tid("x"), imm(1)])
            .ins(
                "mov",
                &[
                    r(1, "xyzw"),
                    Opnd::new(
                        reg::IMMEDIATE_CONSTANT_BUFFER,
                        4,
                        (1, 0xe4),
                        &[Idx::Rel(0, x(0))],
                    ),
                ],
            )
            .ins("ishl", &[r(0, "x"), tid("x"), imm(4)])
            .ins("store_raw", &[u(0, "xyzw"), x(0), rs(1, "xyzw")]);
    });
    emits("icb", &bytes);
}

#[test]
fn other_stages_fall_back() {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    a.ins("ret", &[]);
    let vs = shader(&[], &[], &a);
    assert_eq!(
        dxbc::translate(&vs, Default::default(), &AirTarget::default()).unwrap_err(),
        Fallback::Stage
    );
}

const RET_FLOAT: u32 = 0x5555;
const TEX2D: u32 = 3;
const TEX2DARRAY: u32 = 8;

fn samp(n: u32, lane: &str) -> Opnd {
    Opnd::src(reg::SAMPLER, &[n], lane)
}

/// sample_l (with an immediate offset), sample_c_lz on a 2D array (a depth texture),
/// gather4 of the green channel, ld, resinfo and a read-write typed UAV.
#[test]
fn textures_samplers_and_typed_uavs_emit() {
    let bytes = cs(|a| {
        dcl(
            a,
            "dcl_resource",
            TEX2D,
            Opnd::bare(reg::RESOURCE, &[0]),
            &[RET_FLOAT],
        );
        dcl(
            a,
            "dcl_resource",
            TEX2DARRAY,
            Opnd::bare(reg::RESOURCE, &[1]),
            &[RET_FLOAT],
        );
        dcl(a, "dcl_sampler", 0, Opnd::bare(reg::SAMPLER, &[0]), &[]);
        dcl(a, "dcl_sampler", 1, Opnd::bare(reg::SAMPLER, &[1]), &[]);
        dcl(
            a,
            "dcl_unordered_access_view_typed",
            TEX2D,
            Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[0]),
            &[RET_FLOAT],
        );
        a.ins("utof", &[r(0, "xyz"), tid("xyzx")])
            .ins("mul", &[r(0, "xyz"), rs(0, "xyzx"), Opnd::immf([0.01; 4])])
            .full(
                "sample_l",
                0,
                &[offset(1, -1, 0)],
                &[
                    r(1, "xyzw"),
                    rs(0, "xyxx"),
                    t(0, "xyzw"),
                    samp(0, "xxxx"),
                    Opnd::immf([1.5; 4]),
                ],
                &[],
            )
            .ins(
                "sample_c_lz",
                &[
                    r(2, "x"),
                    rs(0, "xyzx"),
                    t(1, "xxxx"),
                    samp(1, "xxxx"),
                    x(0),
                ],
            )
            .ins(
                "gather4",
                &[r(3, "xyzw"), rs(0, "xyxx"), t(0, "xyzw"), samp(0, "yyyy")],
            )
            .ins("mov", &[r(0, "xyzw"), tid("xyxx")])
            .full(
                "ld",
                0,
                &[offset(0, 1, 0)],
                &[r(0, "xyzw"), rs(0, "xyzw"), t(0, "wzyx")],
                &[],
            )
            .ins("add", &[r(1, "xyzw"), rs(1, "xyzw"), rs(3, "xyzw")])
            .ins("add", &[r(1, "xyzw"), rs(1, "xyzw"), rs(0, "xyzw")])
            .ins("add", &[r(1, "x"), rs(1, "x"), rs(2, "x")])
            .ins(
                "store_uav_typed",
                &[u(0, "xyzw"), tid("xyyy"), rs(1, "xyzw")],
            )
            .ins(
                "ld_uav_typed",
                &[
                    r(2, "xyzw"),
                    tid("xyyy"),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xyzw"),
                ],
            )
            .insc("resinfo", 2, &[r(3, "xyzw"), imm(0), t(0, "xyzw")])
            .ins("iadd", &[r(3, "xyzw"), rs(3, "xyzw"), rs(2, "xyzw")])
            .ins(
                "store_uav_typed",
                &[u(0, "xyzw"), tid("xyyy"), rs(3, "xyzw")],
            );
    });
    let ll = emits_with("textures", &bytes, exec_opts());
    for want in [
        "%struct._texture_2d_t = type opaque",
        "%struct._sampler_t = type opaque",
        "!\"texture2d<float, sample>\"",
        "!\"depth2d_array<float, sample>\"",
        "!\"texture2d<float, read_write>\"",
        "!\"air.sampler\"",
        "@air.sample_texture_2d.v4f32(",
        "@air.sample_compare_depth_2d_array.f32(",
        "@air.gather_texture_2d.v4f32(",
        "@air.read_texture_2d.v4f32(%struct._texture_2d_t addrspace(1)*, <2 x i32>, i32, i32)",
        "@air.write_texture_2d.v4f32(",
        "@air.fence_texture_2d(",
        "@air.get_num_mip_levels_texture_2d(",
        "<2 x i32> <i32 1, i32 -1>",
    ] {
        assert!(ll.contains(want), "missing {want}:\n{ll}");
    }
    assert!(
        !ll.contains("get_read_sampler"),
        "AIR 2.6 has no read sampler:\n{ll}"
    );
    // without MslOpt::HWLD a float texture's guarded ld needs the format's alpha default,
    // which AIR cannot fetch: the shader builds from MSL
    let guarded = dxbc::translate(
        &bytes,
        Options {
            msl: MslOpt(MslOpt::SPECLOAD),
            ..Default::default()
        },
        &AirTarget::default(),
    );
    assert!(
        matches!(&guarded, Err(Fallback::Refused(r)) if r.contains("alpha default")),
        "{:?}",
        guarded.err()
    );
}

/// Atomics on typed UAVs (texture buffers and textures) use Apple's texture atomics, as the MSL
/// path's u#.atomic_fetch_*(); min/max of the other signedness stays on the MSL path's refusal.
#[test]
fn typed_uav_atomics_emit() {
    const BUFFER: u32 = 1;
    let decl = |a: &mut Asm| {
        dcl(
            a,
            "dcl_unordered_access_view_typed",
            BUFFER,
            Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[0]),
            &[0x3333],
        );
        dcl(
            a,
            "dcl_unordered_access_view_typed",
            TEX2DARRAY,
            Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[1]),
            &[0x4444],
        );
    };
    let bytes = cs(|a| {
        decl(a);
        a.ins("atomic_imin", &[u(0, "x"), tid("xxxx"), tid("x")])
            .ins(
                "imm_atomic_umax",
                &[r(0, "x"), u(1, "x"), tid("xyzx"), tid("x")],
            )
            .ins(
                "imm_atomic_iadd",
                &[r(0, "y"), u(1, "x"), tid("xyzx"), imm(1)],
            )
            .ins(
                "store_uav_typed",
                &[u(1, "xyzw"), tid("xyzx"), rs(0, "xyxx")],
            );
    });
    let ll = emits_with("typed_atomics", &bytes, exec_opts());
    for want in [
        "@air.atomic_fetch_min_explicit_texture_buffer_1d.s.v4i32(%struct._texture_buffer_1d_t addrspace(1)*, i32, <4 x i32>, i32, i32)",
        "@air.atomic_fetch_max_explicit_texture_2d_array.u.v4i32(%struct._texture_2d_array_t addrspace(1)*, <2 x i32>, i32, <4 x i32>, i32, i32)",
        "@air.atomic_fetch_add_explicit_texture_2d_array.u.v4i32(",
        "i32 0, i32 3)",
        "!\"texture_buffer<int, read_write>\"",
    ] {
        assert!(ll.contains(want), "missing {want}:\n{ll}");
    }
    let mixed = cs(|a| {
        decl(a);
        a.ins("atomic_imax", &[u(1, "x"), tid("xyzx"), tid("x")]);
    });
    assert!(dxbc::translate(&mixed, exec_opts(), &AirTarget::default()).is_err());
}

/// Raw/structured SRVs bind as device buffers under MslOpt::SRVBUF (the executor's
/// default) and as texture_buffer<uint> reads without it (or once the counters take the free
/// buffer slots), as the MSL path binds them.
#[test]
fn srv_buffers_and_texture_buffers_emit() {
    let bytes = cs(|a| {
        uav_raw(a, 0);
        dcl(
            a,
            "dcl_resource_structured",
            0,
            Opnd::bare(reg::RESOURCE, &[0]),
            &[16],
        );
        a.ins(
            "ld_structured",
            &[r(0, "xyzw"), tid("x"), imm(4), t(0, "xyzw")],
        )
        .ins("ishl", &[r(1, "x"), tid("x"), imm(4)])
        .ins("store_raw", &[u(0, "xyzw"), x(1), rs(0, "xyzw")]);
    });
    let ll = emits_with("srvbuf", &bytes, exec_opts());
    assert!(
        ll.contains("!\"air.buffer\", !\"air.location_index\""),
        "{ll}"
    );
    let ll = emits_with("srvtb", &bytes, Default::default());
    for want in [
        "!\"texture_buffer<uint, read>\"",
        "@air.get_width_texture_buffer_1d(",
        "@air.read_texture_buffer_1d.u.v4i32(%struct._texture_buffer_1d_t addrspace(1)*, i32, i32)",
    ] {
        assert!(ll.contains(want), "missing {want}:\n{ll}");
    }
}

fn dxbc_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "dxbc") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn dumped_corpus_emits_or_falls_back() {
    let Some(root) = std::env::var_os("VMMATE_AIR_DXBC_CORPUS") else {
        println!("SKIP corpus: VMMATE_AIR_DXBC_CORPUS not set");
        return;
    };
    let mut ok = 0;
    let mut reasons = std::collections::BTreeMap::<String, u32>::new();
    let mut internal = Vec::new();
    for f in dxbc_files(Path::new(&root)) {
        let bytes = std::fs::read(&f).unwrap();
        match dxbc::translate(&bytes, exec_opts(), &AirTarget::default()) {
            Ok(s) => {
                ok += 1;
                assert!(metallib::parse(&s.metallib).is_ok(), "{}", f.display());
                check_with_llvm(
                    &f.file_stem().unwrap().to_string_lossy(),
                    &bytes,
                    exec_opts(),
                );
            }
            Err(Fallback::Internal(e)) => internal.push(format!("{}: {e}", f.display())),
            Err(e) => *reasons.entry(e.reason().to_string()).or_default() += 1,
        }
    }
    println!("CORPUS emitted {ok}; fallbacks {reasons:?}");
    assert!(internal.is_empty(), "internal errors: {internal:#?}");
}

fn kind_token(k: TextureKind) -> &'static str {
    match k {
        TextureKind::Buffer => "buf",
        TextureKind::Texture1D => "1d",
        TextureKind::Texture1DArray => "1da",
        TextureKind::Texture2D => "2d",
        TextureKind::Texture2DArray => "2da",
        TextureKind::Texture2DMS => "2dms",
        TextureKind::Texture2DMSArray => "2dmsa",
        TextureKind::Texture3D => "3d",
        TextureKind::TextureCube => "cube",
        TextureKind::TextureCubeArray => "cubea",
        TextureKind::RawBuffer | TextureKind::StructuredBuffer { .. } => "tbuf",
    }
}

fn comp_token(c: ComponentType) -> &'static str {
    match c {
        ComponentType::Float => "float",
        ComponentType::Uint => "uint",
        ComponentType::Sint => "int",
    }
}

/// With VMMATE_AIR_DUMP_DIR set, writes every emitting corpus shader's metallib, its MSL
/// source and a cases.txt line with its bindings, for the air-diff harness (AIR vs MSL on the
/// same resources, on a Mac).
#[test]
fn dumped_corpus_for_air_check() {
    let (Some(root), Some(out)) = (
        std::env::var_os("VMMATE_AIR_DXBC_CORPUS"),
        std::env::var_os("VMMATE_AIR_DUMP_DIR"),
    ) else {
        println!("SKIP dump: VMMATE_AIR_DXBC_CORPUS or VMMATE_AIR_DUMP_DIR not set");
        return;
    };
    let out = PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();
    let mut cases = String::new();
    for f in dxbc_files(Path::new(&root)) {
        let bytes = std::fs::read(&f).unwrap();
        let Ok(s) = dxbc::translate(&bytes, exec_opts(), &AirTarget::default()) else {
            continue;
        };
        let game = f
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = format!("{game}-{}", f.file_stem().unwrap().to_string_lossy());
        std::fs::write(out.join(format!("{name}.metallib")), &s.metallib).unwrap();
        std::fs::write(out.join(format!("{name}.metal")), &s.msl.source).unwrap();
        let tg = s.msl.threads_per_group.unwrap_or([1, 1, 1]);
        let r = &s.msl.resources;
        let mut line = format!("{name} {} {} {} {}", s.msl.entry, tg[0], tg[1], tg[2]);
        for b in &r.constant_buffers {
            line += &format!(" cb:{}:{}", b.slot, b.vec4s.max(1) * 16);
        }
        for b in &r.uavs {
            match b.kind {
                TextureKind::RawBuffer | TextureKind::StructuredBuffer { .. } => {
                    line += &format!(" ub:{}:65536", b.slot)
                }
                k => {
                    line += &format!(
                        " uav:{}:{}:{}:0",
                        b.slot,
                        kind_token(k),
                        comp_token(b.component)
                    )
                }
            }
        }
        for b in &r.srv_buffers {
            line += &format!(" sb:{}:65536", b.slot);
        }
        if let Some(slot) = r.uav_sizes_slot {
            line += &format!(" sizes:{slot}");
        }
        for b in &r.textures {
            line += &format!(
                " tex:{}:{}:{}:{}",
                b.slot,
                kind_token(b.kind),
                comp_token(b.component),
                u8::from(b.depth)
            );
        }
        for b in &r.samplers {
            line += &format!(" smp:{}:{}", b.slot, u8::from(b.comparison));
        }
        cases += &line;
        cases.push('\n');
    }
    std::fs::write(out.join("cases.txt"), cases).unwrap();
}

/// globallycoherent UAVs are device-coherent only on the MSL route: such a kernel
/// falls back to it with a reason.
#[test]
fn globallycoherent_uavs_keep_the_msl_route() {
    if !vmmate_dxbc::msl::coherent() {
        return;
    }
    let bytes = cs(|a| {
        a.full(
            "dcl_unordered_access_view_raw",
            1 << 5,
            &[],
            &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[0])],
            &[],
        );
        a.ins("store_raw", &[u(0, "x"), imm(0), tid("xxxx")]);
    });
    let r = dxbc::translate(&bytes, Options::default(), &AirTarget::default());
    assert!(
        matches!(&r, Err(Fallback::Refused(m)) if m.contains("globallycoherent")),
        "{:?}",
        r.err()
    );
}
