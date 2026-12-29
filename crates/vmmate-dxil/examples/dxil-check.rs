//! Translate every DXIL shader under the given directories without compiling: the CPU half of
//! the board (`vmmate-metal`'s `dxil_board` example adds Metal compilation).
//!
//! `cargo run -p vmmate-dxil --example dxil-check -- [-v] <dir>...`: every `.cso` / `.dxil`,
//! both binding models, refusal classes per directory.
//!
//! `cargo run -p vmmate-dxil --example dxil-check -- --census <root>`: the DXIL census of a dump
//! tree, one title per directory under `<root>` (docs/designs/dxil.md §9). DXIL is found by
//! content, so D3D11 dumps (`*.dxbc`), input-layout blobs and MSL files are counted, not
//! translated. Each distinct shader (FNV-64 of its bytes) is translated the way vmmate-gpu does
//! at run time, and its SFI0 feature bits are tallied against the verdict. The runtime truth
//! comes from the same tree: `<fnv>.err.txt` files (`VMMATE_GPU_DUMP_MSL`) and the
//! `vmmate-gpu: refusal n=<n> <class>` lines of any `*.log`. The report prints counts, classes
//! and FNV-64 names only: no bytecode, no paths.

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use vmmate_dxil::container::{Container, ShaderKind};
use vmmate_dxil::meta::ResClass;
use vmmate_dxil::msl::{Binding, SlotRange};
use vmmate_dxil::{Options, Shader};

fn walk(d: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(d) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(&p, out);
        } else if ft.is_file() {
            out.push(p);
        }
    }
}

fn class(e: &str) -> String {
    e.split_whitespace()
        .take(7)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect()
}

/// vmmate-gpu's `refusal_class` (shader.rs), kept identical so offline, `err.txt` and
/// engine.log classes compare: the stage (`ps:`) and the first seven words after the
/// `dxil translate:` / `unsupported:` prefixes, digits as `#`, at most 160 characters.
fn refusal_class(msg: &str) -> String {
    let mut m = msg.trim();
    let mut stage = None;
    loop {
        let w = m.split_whitespace().next().unwrap_or("");
        let rest = if let Some(r) = m.strip_prefix("dxil translate:") {
            r
        } else if let Some(r) = m.strip_prefix("unsupported:") {
            r
        } else if stage.is_none() && w.len() == 3 && w.ends_with(':') {
            stage = Some(w);
            m.strip_prefix(w).unwrap_or_default()
        } else {
            break;
        };
        m = rest.trim_start();
    }
    stage
        .into_iter()
        .chain(m.split_whitespace().take(7))
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .take(160)
        .collect()
}

/// A class read from a runtime file (err.txt, engine.log): untrusted text, so any word that
/// could be a path (a separator in it) is replaced and the report names no file.
fn runtime_class(msg: &str) -> String {
    refusal_class(msg)
        .split(' ')
        .map(|w| if w.contains(['/', '\\']) { "<path>" } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fnv64(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, x| {
        (h ^ u64::from(*x)).wrapping_mul(0x100_0000_01b3)
    })
}

/// The name a report may show for a file: its stem when that is a dump's 16-hex-digit FNV
/// (`ps-<fnv>.dxbc`, `<fnv>.dxil`), else the FNV-64 of its bytes.
fn shown_name(p: &Path, bytes: &[u8]) -> String {
    let stem = p
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split('.').next())
        .unwrap_or("");
    let hex = stem.rsplit('-').next().unwrap_or("");
    if hex.len() == 16 && hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        hex.to_ascii_lowercase()
    } else {
        format!("{:016x}", fnv64(bytes))
    }
}

/// SFI0 bits (`ShaderFeatureInfo_*`, DXC v1.9.2609 DxilConstants.h).
const SFI0: &[(u64, &str)] = &[
    (0x1, "Doubles"),
    (0x2, "ComputeShadersPlusRawAndStructuredBuffersViaShader4X"),
    (0x4, "UAVsAtEveryStage"),
    (0x8, "64UAVs"),
    (0x10, "MinimumPrecision"),
    (0x20, "11_1_DoubleExtensions"),
    (0x40, "11_1_ShaderExtensions"),
    (0x80, "LEVEL9ComparisonFiltering"),
    (0x100, "TiledResources"),
    (0x200, "StencilRef"),
    (0x400, "InnerCoverage"),
    (0x800, "TypedUAVLoadAdditionalFormats"),
    (0x1000, "ROVs"),
    (
        0x2000,
        "ViewportAndRTArrayIndexFromAnyShaderFeedingRasterizer",
    ),
    (0x4000, "WaveOps"),
    (0x8000, "Int64Ops"),
    (0x10000, "ViewID"),
    (0x20000, "Barycentrics"),
    (0x40000, "NativeLowPrecision"),
    (0x80000, "ShadingRate"),
    (0x10_0000, "Raytracing_Tier_1_1"),
    (0x20_0000, "SamplerFeedback"),
    (0x40_0000, "AtomicInt64OnTypedResource"),
    (0x80_0000, "AtomicInt64OnGroupShared"),
    (0x100_0000, "DerivativesInMeshAndAmpShaders"),
    (0x200_0000, "ResourceDescriptorHeapIndexing"),
    (0x400_0000, "SamplerDescriptorHeapIndexing"),
    (0x800_0000, "Reserved"),
    (0x1000_0000, "AtomicInt64OnHeapResource"),
    (0x2000_0000, "AdvancedTextureOps"),
    (0x4000_0000, "WriteableMSAATextures"),
    (0x8000_0000, "SampleCmpGradientOrBias"),
    (0x1_0000_0000, "ExtendedCommandInfo"),
    (0x2_0000_0000, "LinearAlgebra"),
];

fn feature_names(flags: u64) -> Vec<String> {
    let known = SFI0.iter().fold(0, |a, (b, _)| a | b);
    let mut v: Vec<String> = SFI0
        .iter()
        .filter(|(b, _)| flags & b != 0)
        .map(|(_, n)| (*n).to_string())
        .collect();
    if flags & !known != 0 {
        v.push(format!("unknown bits {:#x}", flags & !known));
    }
    v
}

/// The register map vmmate-d3d gives a DXIL shader under a root signature that holds each range
/// it declares in a descriptor table (d3d12 objects.rs `stage_code`): vmmate-d3d12
/// `stage_binds_heaps` over the shader's PSV0 table, with typed UAVs numbered apart (protocol
/// 1.14) and table ranges past the slots as heap ranges (1.19), as every current executor binds;
/// plus the one-entry map a dynamic-heap shader gets when nothing else needs one. None: no PSV0.
fn runtime_map(bytes: &[u8], s: &Shader) -> Option<Result<Vec<SlotRange>, String>> {
    use vmmate_d3d12::layout::{self, Stage};
    use vmmate_d3d12::rootsig::{
        Param, Range, RangeKind, RootParam, RootSignature, UNBOUNDED, vis,
    };
    let c = vmmate_dxbc::Container::parse(bytes).ok()?;
    let used = layout::psv_resources(c.chunk(b"PSV0")?.data)?;
    let rs = RootSignature {
        version: 2,
        params: used
            .iter()
            .map(|u| RootParam {
                param: Param::Table(vec![Range {
                    kind: u.kind,
                    count: if u.count == u32::MAX {
                        UNBOUNDED
                    } else {
                        u.count
                    },
                    base: u.lower,
                    space: u.space,
                    flags: 0,
                    offset: 0,
                }]),
                visibility: vis::ALL,
            })
            .collect(),
        ..Default::default()
    };
    let stage = match s.kind {
        ShaderKind::Vertex => Stage::Vertex,
        ShaderKind::Hull => Stage::Hull,
        ShaderKind::Domain => Stage::Domain,
        ShaderKind::Geometry => Stage::Geometry,
        ShaderKind::Pixel => Stage::Pixel,
        _ => Stage::Compute,
    };
    let (_, entries, _) = layout::stage_binds_heaps(&rs, stage, &used, true, true);
    // vmmate-d3d keeps the identity binding then (layout::identity_remap), and the translator
    // refuses the pair under a compact layout
    if layout::heap_beside_cb13(&entries) {
        return Some(Err(
            "dxil translate: unsupported: 14 constant buffers and heap ranges in one stage (buffer 29 is both)"
                .into(),
        ));
    }
    let mut map: Vec<SlotRange> = entries
        .iter()
        .map(|e| SlotRange {
            class: match e.kind {
                RangeKind::Srv => ResClass::Srv,
                RangeKind::Uav => ResClass::Uav,
                RangeKind::Cbv => ResClass::Cbv,
                RangeKind::Sampler => ResClass::Sampler,
            },
            space: e.space,
            lower: e.lower,
            count: e.count,
            slot: e.slot,
        })
        .collect();
    if map.is_empty() {
        map.push(SlotRange {
            class: ResClass::Sampler,
            space: u32::MAX,
            lower: 0,
            count: 1,
            slot: 0,
        });
    }
    Some(Ok(map))
}

/// vmmate-gpu's translation of one parsed shader (shader.rs `translate_dxil`): hull and domain
/// shaders are described, geometry shaders become mesh functions with unlinked inputs, the
/// rest translate alone; raw / structured SRVs are buffers in pixel and compute shaders (the
/// `VMMATE_GPU_SRV_BUFFERS` default), then the executor's own checks. The error is the
/// runtime's message.
fn translate_like_runtime(s: &Shader, binding: Binding) -> Result<(), String> {
    use vmmate_dxil::msl::{gs, tess};
    let opts = Options {
        binding,
        srv_buffers: matches!(s.kind, ShaderKind::Pixel | ShaderKind::Compute),
        ..Default::default()
    };
    let r = match s.kind {
        ShaderKind::Hull | ShaderKind::Domain => tess::describe(s, &opts),
        ShaderKind::Geometry => {
            if let Err(e) = gs::gs_info(s) {
                return Err(format!("dxil geometry shader: {e}"));
            }
            gs::translate_gs_mesh(s, None, &opts, None)
        }
        _ => vmmate_dxil::msl::translate_shader(s, &opts),
    };
    executor_check(&r.map_err(|e| format!("dxil translate: {e}"))?)
}

/// The executor's checks after a translation (vmmate-gpu shader.rs `translate_dxil`, after
/// `dump_msl`), with its messages: the stages it runs, thread groups, vertex attributes, and
/// where each binding must sit in the slot model. Limits from vmmate-gpucmd `cmd::limits`
/// (`UAVS` 32, `REGISTER_UAVS` 16, `TYPED_UAV_BASE` 16) and vmmate-gpu `CB_SLOTS` (14).
fn executor_check(t: &vmmate_dxil::Translated) -> Result<(), String> {
    use vmmate_dxbc::msl::{
        CBUFFER_SLOT_BASE, MAX_THREADS_PER_GROUP, MAX_VERTEX_ATTRIBUTES, UAV_BUFFER_SLOT_BASE,
        UAV_TEXTURE_SLOT_BASE,
    };
    use vmmate_dxil::meta::ResKind;
    const CB_SLOTS: u32 = 14;
    const UAV_SLOTS: u32 = 32;
    const RAW_UAV_SLOTS: u32 = 16;
    const TYPED_UAV_BASE: u32 = 16;
    let fits = |reg: u32, count: u32, width: u32| {
        reg.checked_add(count.max(1))
            .is_some_and(|end| end <= width)
    };
    let stage = t.stage;
    if !matches!(
        stage,
        ShaderKind::Vertex
            | ShaderKind::Pixel
            | ShaderKind::Compute
            | ShaderKind::Geometry
            | ShaderKind::Hull
            | ShaderKind::Domain
    ) {
        return Err(format!("DXIL {stage:?} shaders are not supported yet"));
    }
    if stage == ShaderKind::Compute {
        let g = t.threads_per_group;
        let n = g.iter().try_fold(1u32, |a, &v| a.checked_mul(v));
        if g.contains(&0) || n.is_none_or(|n| n > MAX_THREADS_PER_GROUP) {
            return Err(format!("thread group {g:?}"));
        }
    }
    for v in &t.vertex_inputs {
        if v.attribute >= MAX_VERTEX_ATTRIBUTES || v.cols == 0 || v.cols > 4 {
            return Err(format!("vertex input {}{}", v.semantic, v.semantic_index));
        }
    }
    for b in &t.constant_buffers {
        if b.register >= CB_SLOTS || b.space != 0 || b.slot != CBUFFER_SLOT_BASE + b.register {
            return Err(format!(
                "constant buffer b{} space {} at slot {}",
                b.register, b.space, b.slot
            ));
        }
    }
    let mut srv_buffers = Vec::new();
    let mut raw_uavs = Vec::new();
    let mut ms_arrays = false;
    for r in &t.resources {
        if r.space != 0 {
            return Err(format!(
                "register space {} (slot binding is space 0 only)",
                r.space
            ));
        }
        match r.class {
            ResClass::Srv if r.buffer => {
                if r.slot >= RAW_UAV_SLOTS
                    || r.register >= 128
                    || r.slots != 1
                    || !matches!(stage, ShaderKind::Pixel | ShaderKind::Compute)
                    || srv_buffers.iter().any(|&(_, s)| s == r.slot)
                {
                    return Err(format!(
                        "SRV t{} as a buffer at slot {}",
                        r.register, r.slot
                    ));
                }
                srv_buffers.push((r.register, r.slot));
            }
            ResClass::Srv => {
                if !fits(r.register, r.count, 128) || r.slot != r.register {
                    return Err(format!(
                        "texture t{} x{} at slot {}",
                        r.register, r.count, r.slot
                    ));
                }
                // the executor's texture types: anything else (multisampled arrays) is marked
                ms_arrays |= !matches!(
                    r.kind,
                    ResKind::Texture1D
                        | ResKind::Texture2D
                        | ResKind::Texture1DArray
                        | ResKind::Texture2DArray
                        | ResKind::TextureCube
                        | ResKind::TextureCubeArray
                        | ResKind::Texture3D
                        | ResKind::Texture2DMS
                        | ResKind::TypedBuffer
                        | ResKind::RawBuffer
                        | ResKind::StructuredBuffer
                );
            }
            ResClass::Sampler => {
                if !fits(r.register, r.count, 16) || r.slot != r.register {
                    return Err(format!("sampler s{} at slot {}", r.register, r.slot));
                }
            }
            ResClass::Uav => {
                let n = r.register;
                if n >= UAV_SLOTS || stage == ShaderKind::Vertex {
                    return Err(format!("UAV u{n} x{}", r.count));
                }
                if r.counter && n >= 8 {
                    return Err(format!("UAV counter of u{n}"));
                }
                let raw = matches!(r.kind, ResKind::RawBuffer | ResKind::StructuredBuffer);
                if (r.count > 1 || n >= RAW_UAV_SLOTS) && raw {
                    return Err(format!("UAV u{n} x{}", r.count));
                }
                let slot = match r.kind {
                    ResKind::RawBuffer | ResKind::StructuredBuffer => {
                        raw_uavs.push(n);
                        UAV_BUFFER_SLOT_BASE + n
                    }
                    ResKind::TypedBuffer
                    | ResKind::Texture1D
                    | ResKind::Texture2D
                    | ResKind::Texture1DArray
                    | ResKind::Texture2DArray
                    | ResKind::Texture3D => UAV_TEXTURE_SLOT_BASE + n % TYPED_UAV_BASE,
                    k => return Err(format!("UAV u{n} of kind {k:?}")),
                };
                if r.slot != slot {
                    return Err(format!("UAV u{n} at slot {}", r.slot));
                }
            }
            ResClass::Cbv => {}
        }
    }
    for &(reg, slot) in &srv_buffers {
        if raw_uavs.iter().any(|&n| UAV_BUFFER_SLOT_BASE + n == slot) {
            return Err(format!("SRV t{reg} as a buffer at raw UAV slot {slot}"));
        }
    }
    if ms_arrays {
        return Err("multisampled texture arrays".into());
    }
    Ok(())
}

/// The default-caps verdict: the plain slot model, else registers placed by the root signature's
/// register map ([`runtime_map`]; which registers fit is the app's root signature's business, not
/// the translator's, so a shader one of them takes counts as translated).
fn runtime_verdict(bytes: &[u8], s: &Shader) -> Result<(), String> {
    translate_like_runtime(s, Binding::Slots).or_else(|e| match runtime_map(bytes, s) {
        Some(Ok(m)) => translate_like_runtime(s, Binding::SlotMap(m)),
        Some(Err(why)) => Err(why),
        None => Err(e),
    })
}

/// dxil_board's root model: the shader's own root signature, else one table per class.
fn root_verdict(bytes: &[u8], s: &Shader) -> Result<(), String> {
    let layout = match Container::parse(bytes)
        .ok()
        .and_then(|c| c.root_signature())
    {
        Some(r) => {
            vmmate_dxil::rootsig::parse_rts0(r).map_err(|e| format!("root signature: {e}"))?
        }
        None => vmmate_dxil::rootsig::synthesize(&s.info),
    };
    let o = Options {
        binding: Binding::Root(layout),
        ..Default::default()
    };
    vmmate_dxil::msl::translate_shader(s, &o)
        .map(drop)
        .map_err(|e| format!("dxil translate: {e}"))
}

/// One distinct DXIL shader of a title.
struct Entry {
    name: String,
    kind: String,
    model: String,
    flags: u64,
    runtime: Result<(), String>,
    root: Result<(), String>,
    /// The verdict with 64-bit typed UAVs kept wide (`VMMATE_D3D12_CAPS=next` on an Apple8+/9+
    /// GPU whose ulong-atomics self-test passes), kept only when it differs: by default
    /// vmmate-gpu narrows them on every chip (shader.rs `translate_dxil`).
    caps_next: Option<Result<(), String>>,
}

fn census_entry(name: String, bytes: &[u8]) -> Entry {
    let c = Container::parse(bytes).ok();
    let (kind, model) = match c.as_ref().map(|c| c.program()) {
        Some(Ok(p)) => (
            p.kind.profile().to_string(),
            format!("{}.{}", p.major, p.minor),
        ),
        _ => ("?".into(), "?".into()),
    };
    let flags = c.as_ref().map_or(0, |c| c.feature_flags());
    let (runtime, root, caps_next) = match vmmate_dxil::parse(bytes) {
        Err(err) => {
            let e = Err(format!("dxil: {err}"));
            (e.clone(), e, None)
        }
        Ok(wide) => {
            let mut s = wide.clone();
            vmmate_dxil::meta::narrow_atomic64(&mut s.info.resources);
            let runtime = runtime_verdict(bytes, &s);
            let root = root_verdict(bytes, &s);
            let mut caps_next = None;
            if wide.info.resources.uavs.iter().any(|r| r.atomic64) {
                let v = runtime_verdict(bytes, &wide);
                if v.is_ok() != runtime.is_ok() {
                    caps_next = Some(v);
                }
            }
            (runtime, root, caps_next)
        }
    };
    Entry {
        name,
        kind,
        model,
        flags,
        runtime,
        root,
        caps_next,
    }
}

/// Everything a title's directory holds.
#[derive(Default)]
struct Title {
    files: usize,
    /// DXBC containers without a DXIL part (SM 4/5 shaders, input-layout blobs).
    dxbc: usize,
    msl: usize,
    other: usize,
    too_big: usize,
    shaders: BTreeMap<u64, Entry>,
    /// Runtime refusals with the dumped container: class -> dump names.
    err_txt: BTreeMap<String, BTreeSet<String>>,
    /// engine.log refusal lines: class -> the largest n logged.
    logged: BTreeMap<String, u64>,
}

/// Files above this are not shaders (the runtime caps a process's dumps at 256 MB in all).
const MAX_FILE: u64 = 64 << 20;
/// The part of a log read (a run's engine.log is far smaller).
const MAX_LOG: u64 = 1 << 30;
/// A log line longer than this is skipped (refusal lines are under 200 bytes).
const MAX_LINE: u64 = 64 << 10;

fn scan_title(dir: &Path) -> Title {
    let mut files = Vec::new();
    walk(dir, &mut files);
    files.sort();
    let mut t = Title::default();
    for f in &files {
        t.files += 1;
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".metal") {
            t.msl += 1;
            continue;
        }
        if name.ends_with(".log") {
            scan_log(f, &mut t.logged);
            continue;
        }
        if std::fs::metadata(f).map_or(true, |m| m.len() > MAX_FILE) {
            t.too_big += 1;
            continue;
        }
        let Ok(bytes) = std::fs::read(f) else {
            t.other += 1;
            continue;
        };
        if name.ends_with(".err.txt") {
            let msg = String::from_utf8_lossy(&bytes);
            t.err_txt
                .entry(runtime_class(&msg))
                .or_default()
                .insert(shown_name(f, &bytes));
            continue;
        }
        if !bytes.starts_with(b"DXBC") {
            t.other += 1;
            continue;
        }
        if !vmmate_dxil::is_dxil(&bytes) {
            t.dxbc += 1;
            continue;
        }
        let h = fnv64(&bytes);
        t.shaders
            .entry(h)
            .or_insert_with(|| census_entry(shown_name(f, &bytes), &bytes));
    }
    t
}

/// `vmmate-gpu: refusal n=<n> <class>` lines (shader.rs `count_refusal`): the largest n per class.
fn scan_log(f: &Path, logged: &mut BTreeMap<String, u64>) {
    const TAG: &str = "vmmate-gpu: refusal n=";
    let Ok(file) = std::fs::File::open(f) else {
        return;
    };
    let mut r = std::io::BufReader::new(std::io::Read::take(file, MAX_LOG));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match std::io::Read::take(&mut r, MAX_LINE).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.last() != Some(&b'\n') && buf.len() as u64 == MAX_LINE {
            // an over-long line: skip the rest of it
            if r.skip_until(b'\n').is_err() {
                break;
            }
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let Some((_, rest)) = line.split_once(TAG) else {
            continue;
        };
        let (n, cls) = rest.split_once(' ').unwrap_or((rest, ""));
        let Ok(n) = n.parse::<u64>() else { continue };
        let e = logged.entry(runtime_class(cls)).or_insert(0);
        *e = (*e).max(n);
    }
}

/// Markdown table cells hold no pipes or newlines.
fn cell(s: &str) -> String {
    s.replace('|', "/").replace(['\n', '\r'], " ")
}

/// Class -> the shown names of the shaders whose verdict failed with it.
fn classes<'a>(
    it: impl Iterator<Item = (&'a Result<(), String>, &'a str)>,
) -> BTreeMap<String, Vec<&'a str>> {
    let mut m: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (r, name) in it {
        if let Err(e) = r {
            m.entry(refusal_class(e)).or_default().push(name);
        }
    }
    m
}

fn census(root: &Path) -> String {
    use std::fmt::Write;
    let mut titles: Vec<(String, PathBuf)> = Vec::new();
    let mut loose = false;
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            match e.file_type() {
                Ok(ft) if ft.is_dir() => {
                    titles.push((e.file_name().to_string_lossy().into_owned(), e.path()))
                }
                Ok(ft) if ft.is_file() => loose = true,
                _ => {}
            }
        }
    }
    titles.sort();
    let mut o = String::new();
    let _ = writeln!(o, "# DXIL census: {} titles\n", titles.len());
    let _ = writeln!(
        o,
        "Verdict: translatable under some root signature, as vmmate-gpu translates at run time \
         in its default caps mode: hull/domain described, GS as mesh functions, SRV buffers in \
         ps/cs, the slot model or vmmate-d3d's register map (stage_binds_heaps over the PSV0 \
         table: typed UAVs numbered apart, table ranges past the slots as heap ranges; the runtime \
         uses the one its PSO's root signature picks), 64-bit typed UAVs narrowed, then the \
         executor's checks. \
         Texture records (VMMATE_GPU_RECORDS, default off) are not modelled. caps=next: the \
         verdict where VMMATE_D3D12_CAPS=next runs on an Apple8+/9+ GPU whose self-test passes. \
         Root model: dxil_board's (RTS0 or one table per class). Shaders are distinct by the \
         FNV-64 of their bytes."
    );
    if loose {
        let _ = writeln!(
            o,
            "\nFiles directly under the root are not counted: one directory per title."
        );
    }
    // class -> (titles, offline shaders, err.txt shaders, largest logged n)
    let mut all: BTreeMap<String, (BTreeSet<String>, usize, usize, u64)> = BTreeMap::new();
    for (title, dir) in &titles {
        let t = scan_title(dir);
        let n = t.shaders.len();
        let _ = writeln!(o, "\n## {}\n", cell(title));
        let _ = writeln!(
            o,
            "{} files: {n} distinct DXIL shaders, {} DXBC (SM 4/5 or layout blobs), {} MSL, {} other, {} over 64 MB",
            t.files, t.dxbc, t.msl, t.other, t.too_big
        );
        let mut kinds: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for e in t.shaders.values() {
            *kinds.entry((&e.kind, &e.model)).or_default() += 1;
        }
        let ks: Vec<String> = kinds
            .iter()
            .map(|((k, m), c)| format!("{k}_{m} {c}"))
            .collect();
        let _ = writeln!(
            o,
            "\nkinds: {}",
            if ks.is_empty() {
                "none".into()
            } else {
                ks.join(", ")
            }
        );
        let rt = t.shaders.values().filter(|e| e.runtime.is_ok()).count();
        let ro = t.shaders.values().filter(|e| e.root.is_ok()).count();
        let next = t.shaders.values().filter(|e| e.caps_next.is_some()).count();
        let _ = writeln!(
            o,
            "translated (default caps): {rt}/{n}; root model: {ro}/{n}; verdict differs under caps=next, Apple8+/9+ self-test passes: {next}"
        );
        let offline = classes(t.shaders.values().map(|e| (&e.runtime, e.name.as_str())));
        if !offline.is_empty() {
            let _ = writeln!(
                o,
                "\n| offline refusal class | shaders | e.g. |\n|---|---|---|"
            );
            let mut cs: Vec<_> = offline.iter().collect();
            cs.sort_by_key(|(c, v)| (std::cmp::Reverse(v.len()), *c));
            for (c, v) in cs {
                let _ = writeln!(
                    o,
                    "| {} | {} | {} |",
                    cell(c),
                    v.len(),
                    v.first().unwrap_or(&"")
                );
                let a = all.entry(c.clone()).or_default();
                a.0.insert(title.clone());
                a.1 += v.len();
            }
        }
        let root_only = classes(
            t.shaders
                .values()
                .filter(|e| e.runtime.is_ok())
                .map(|e| (&e.root, e.name.as_str())),
        );
        if !root_only.is_empty() {
            let _ = writeln!(
                o,
                "\n| root model only: class | shaders | e.g. |\n|---|---|---|"
            );
            for (c, v) in &root_only {
                let _ = writeln!(
                    o,
                    "| {} | {} | {} |",
                    cell(c),
                    v.len(),
                    v.first().unwrap_or(&"")
                );
            }
        }
        let m1s = classes(
            t.shaders
                .values()
                .filter_map(|e| Some((e.caps_next.as_ref()?, e.name.as_str()))),
        );
        if !m1s.is_empty() {
            let _ = writeln!(
                o,
                "\n| caps=next, Apple8+/9+ self-test passes, only: class | shaders | e.g. |\n|---|---|---|"
            );
            for (c, v) in &m1s {
                let _ = writeln!(
                    o,
                    "| {} | {} | {} |",
                    cell(c),
                    v.len(),
                    v.first().unwrap_or(&"")
                );
            }
        }
        if !t.err_txt.is_empty() || !t.logged.is_empty() {
            let _ = writeln!(
                o,
                "\n| runtime refusal class | err.txt shaders | engine.log max n | offline agrees |\n|---|---|---|---|"
            );
            let keys: BTreeSet<&String> = t.err_txt.keys().chain(t.logged.keys()).collect();
            for c in keys {
                let dumped = t.err_txt.get(c).map_or(0, |s| s.len());
                let logged = t.logged.get(c).copied().unwrap_or(0);
                let agrees = if offline.contains_key(c) {
                    "yes"
                } else if dumped == 0 {
                    "no dumped file"
                } else {
                    "no"
                };
                let _ = writeln!(o, "| {} | {dumped} | {logged} | {agrees} |", cell(c));
                let a = all.entry(c.clone()).or_default();
                a.0.insert(title.clone());
                a.2 += dumped;
                a.3 = a.3.max(logged);
            }
        }
        let mut feats: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for e in t.shaders.values() {
            for f in feature_names(e.flags) {
                let x = feats.entry(f).or_default();
                x.0 += 1;
                x.1 += usize::from(e.runtime.is_err());
            }
        }
        if !feats.is_empty() {
            let _ = writeln!(o, "\n| SFI0 feature | shaders | refused |\n|---|---|---|");
            for (f, (c, r)) in &feats {
                let _ = writeln!(o, "| {f} | {c} | {r} |");
            }
        }
    }
    if !all.is_empty() {
        let _ = writeln!(
            o,
            "\n## Classes across titles\n\n| class | titles | offline shaders | err.txt shaders | engine.log max n |\n|---|---|---|---|---|"
        );
        let mut v: Vec<_> = all.into_iter().collect();
        v.sort_by(|(ca, a), (cb, b)| {
            (b.0.len(), b.1 + b.2, b.3)
                .cmp(&(a.0.len(), a.1 + a.2, a.3))
                .then_with(|| ca.cmp(cb))
        });
        for (c, (ts, off, dumped, logged)) in v {
            let ts: Vec<String> = ts.iter().map(|t| cell(t)).collect();
            let _ = writeln!(
                o,
                "| {} | {} | {off} | {dumped} | {logged} |",
                cell(&c),
                ts.join(", ")
            );
        }
    }
    o
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--census") {
        let [_, root] = args.as_slice() else {
            eprintln!("usage: dxil-check --census <root with one directory per title>");
            std::process::exit(2);
        };
        print!("{}", census(Path::new(root)));
        return;
    }
    let verbose = args.iter().any(|a| a == "-v");
    args.retain(|a| a != "-v");
    for dir in &args {
        let mut files = Vec::new();
        walk(Path::new(dir), &mut files);
        files.retain(|p| p.extension().is_some_and(|x| x == "cso" || x == "dxil"));
        files.sort();
        let (mut ok_slots, mut ok_root) = (0, 0);
        let mut reasons: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for f in &files {
            let Ok(bytes) = std::fs::read(f) else {
                continue;
            };
            let mut errs = Vec::new();
            match vmmate_dxil::translate(&bytes, &vmmate_dxil::Options::default()) {
                Ok(_) => ok_slots += 1,
                Err(e) => errs.push(format!("slots: {e}")),
            }
            let layout = Container::parse(&bytes)
                .ok()
                .and_then(|c| c.root_signature().map(vmmate_dxil::rootsig::parse_rts0))
                .unwrap_or_else(|| {
                    vmmate_dxil::parse(&bytes).map(|s| vmmate_dxil::rootsig::synthesize(&s.info))
                });
            match layout {
                Ok(l) => {
                    let o = vmmate_dxil::Options {
                        binding: Binding::Root(l),
                        ..Default::default()
                    };
                    match vmmate_dxil::translate(&bytes, &o) {
                        Ok(_) => ok_root += 1,
                        Err(e) => errs.push(format!("root: {e}")),
                    }
                }
                Err(e) => errs.push(format!("root signature: {e}")),
            }
            for e in errs {
                if verbose {
                    println!("  {}: {e}", f.display());
                }
                let ent = reasons
                    .entry(class(&e))
                    .or_insert((0, f.display().to_string()));
                ent.0 += 1;
            }
        }
        println!(
            "{dir}: {} shaders; translate: root model {ok_root}, slot model {ok_slots}",
            files.len()
        );
        let mut rs: Vec<_> = reasons.into_iter().collect();
        rs.sort_by_key(|x| std::cmp::Reverse(x.1.0));
        for (r, (n, example)) in rs.iter().take(40) {
            println!("  {n:5}  {r}   e.g. {example}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probes_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/probes")
    }

    /// Every SM 6.x feature probe (tests/probes, built by its build.sh) and its default-caps
    /// verdict: None = translated, Some(class) = refused with that class. The table in
    /// docs/designs/dxil.md §9 is this one; part 2 changes rows on purpose.
    const PROBES: &[(&str, Option<&str>)] = &[
        ("sm60_bindless_space1_ps", None),
        ("sm60_clipcull_vs", None),
        (
            "sm60_double_cs",
            Some("cs: double precision (Metal has no doubles)"),
        ),
        (
            "sm60_evaluate_ps",
            Some("ps: pull-model attribute evaluation"),
        ),
        (
            "sm60_gs_stream1_gs",
            Some("dxil geometry shader: unsupported: geometry shader streams"),
        ),
        (
            "sm60_innercoverage_ps",
            Some("ps: dx.op.InnerCoverage (##)"),
        ),
        ("sm60_int64_cs", None),
        (
            "sm60_isoline_hs",
            Some("isoline tessellation (Metal has no isoline domain)"),
        ),
        ("sm60_minprec_ps", None),
        ("sm60_quad_ps", None),
        ("sm60_rov_ps", None),
        ("sm60_rtindex_vs", None),
        ("sm60_stencilref_ps", None),
        ("sm60_tess_ds", None),
        ("sm60_tess_hs", None),
        ("sm60_uav64_cs", None),
        ("sm60_uav_array_cs", None),
        (
            "sm60_uav_vs",
            Some("vs: UAVs outside pixel and compute shaders"),
        ),
        ("sm60_wave_cs", None),
        ("sm61_barycentrics_ps", Some("ps: GetAttributeAtVertex")),
        ("sm61_viewid_vs", None),
        ("sm62_godot_uavs_cs", None),
        ("sm62_native16_cs", None),
        (
            "sm63_raytracing_lib",
            Some("dxil: malformed DXIL: entry point function"),
        ),
        ("sm64_dot_cs", None),
        (
            "sm64_shadingrate_ps",
            Some("ps: pixel input system value ## (SV_ShadingRate)"),
        ),
        (
            "sm65_amp_as",
            Some("DXIL Amplification shaders are not supported yet"),
        ),
        (
            "sm65_feedback_ps",
            Some("ps: texture kind FeedbackTexture#D"),
        ),
        (
            "sm65_mesh_ms",
            Some("DXIL Mesh shaders are not supported yet"),
        ),
        (
            "sm65_rayquery_cs",
            Some("cs: texture kind RtAccelerationStructure"),
        ),
        ("sm65_wavematch_cs", None),
        (
            "sm66_atomic64_shared_cs",
            Some("cs: ##-bit groupshared atomics"),
        ),
        (
            "sm66_atomic64_typed_cs",
            Some("cs: ##-bit atomics on a texture without the"),
        ),
        ("sm66_derivatives_cs", None),
        ("sm66_heap_ps", None),
        ("sm66_helper_ps", None),
        (
            "sm66_mesh_derivatives_ms",
            Some("DXIL Mesh shaders are not supported yet"),
        ),
        ("sm66_pack_cs", None),
        ("sm66_wavesize_cs", None),
        ("sm67_helperlanes_ps", None),
        (
            "sm67_msaa_uav_cs",
            Some("cs: dx.op.TextureStoreSample (###)"),
        ),
        ("sm67_quadany_ps", None),
        ("sm67_texops_ps", None),
        ("sm68_samplecmpbias_ps", None),
        (
            "sm68_startvertex_vs",
            Some("vs: dx.op.StartInstanceLocation (###)"),
        ),
        (
            "sm68_workgraph_lib",
            Some("dxil: malformed DXIL: entry point function"),
        ),
    ];

    fn actual() -> Vec<(String, Option<String>)> {
        let mut v = Vec::new();
        for (name, bytes) in read_probes() {
            let e = census_entry(name.clone(), &bytes);
            v.push((name, e.runtime.err().map(|m| refusal_class(&m))));
        }
        v
    }

    fn read_probes() -> Vec<(String, Vec<u8>)> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(probes_dir()).unwrap().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "cso") {
                let stem = p.file_stem().unwrap().to_string_lossy().into_owned();
                v.push((stem, std::fs::read(&p).unwrap()));
            }
        }
        v.sort();
        v
    }

    #[test]
    fn probe_table_is_pinned() {
        let got = actual();
        let want: Vec<(String, Option<String>)> = PROBES
            .iter()
            .map(|(n, c)| ((*n).to_string(), c.map(str::to_string)))
            .collect();
        let print: Vec<String> = got
            .iter()
            .map(|(n, c)| format!("    (\"{n}\", {c:?}),"))
            .collect();
        assert_eq!(
            got,
            want,
            "probe verdicts changed; actual table:\n{}",
            print.join("\n")
        );
    }

    #[test]
    fn caps_next_verdict_is_reported() {
        let p = read_probes();
        let (_, b) = p
            .iter()
            .find(|(n, _)| n == "sm66_atomic64_typed_cs")
            .unwrap();
        let e = census_entry("x".into(), b);
        assert_eq!(
            refusal_class(e.runtime.as_ref().unwrap_err()),
            "cs: ##-bit atomics on a texture without the"
        );
        assert!(e.caps_next.expect("the wide verdict differs").is_ok());
        // no 64-bit typed UAV: nothing to narrow
        let (_, b) = p.iter().find(|(n, _)| n == "sm60_wave_cs").unwrap();
        assert!(census_entry("x".into(), b).caps_next.is_none());
    }

    /// The strings of vmmate-gpu's own refusal_class test (shader.rs refusals_are_counted_per_class).
    #[test]
    fn refusal_class_matches_vmmate_gpu() {
        for (m, c) in [
            (
                "dxil translate: unsupported: ps: UAV register >= 16 in the slot model",
                "ps: UAV register >= ## in the slot",
            ),
            (
                "vs: unsupported: UAV register >= 16 in the slot model",
                "vs: UAV register >= ## in the slot",
            ),
            (
                "dxil translate: unsupported: 64-bit resource atomics",
                "##-bit resource atomics",
            ),
            ("dx.op.waveMatch (165)", "dx.op.waveMatch (###)"),
        ] {
            assert_eq!(refusal_class(m), c);
        }
        assert_eq!(refusal_class(&"x".repeat(400)).len(), 160);
    }

    #[test]
    fn sfi0_names() {
        assert_eq!(feature_names(0), Vec::<String>::new());
        assert_eq!(feature_names(0x4001), ["Doubles", "WaveOps"]);
        assert_eq!(feature_names(1 << 40), ["unknown bits 0x10000000000"]);
    }

    /// A dump tree with every kind of file the Mac census copies out.
    #[test]
    fn census_of_a_dump_tree() {
        let root = std::env::temp_dir().join(format!("dxil-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let a = root.join("title-a");
        let sub = a.join("msl");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(root.join("title-b")).unwrap();
        let p = read_probes();
        let get = |n: &str| p.iter().find(|(x, _)| x == n).unwrap().1.clone();
        let ev = get("sm60_evaluate_ps");
        let wave = get("sm60_wave_cs");
        std::fs::write(a.join("ps-00112233aabbccdd.dxbc"), &ev).unwrap();
        // the same bytes twice (two PSOs, two dump directories): one distinct shader
        std::fs::write(sub.join("00112233aabbccdd.dxil"), &ev).unwrap();
        std::fs::write(sub.join("whatever.cso"), &wave).unwrap();
        std::fs::write(sub.join("00112233aabbccdd.metal"), "kernel void f() {}").unwrap();
        std::fs::write(
            sub.join("00112233aabbccdd.err.txt"),
            "dxil translate: ps: unsupported: pull-model attribute evaluation",
        )
        .unwrap();
        // a DXBC container with no DXIL part (an input-layout blob or SM 5 shader)
        let mut dxbc = b"DXBC".to_vec();
        dxbc.extend_from_slice(&[0; 16]);
        dxbc.extend_from_slice(&1u32.to_le_bytes());
        dxbc.extend_from_slice(&32u32.to_le_bytes());
        dxbc.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(a.join("layout-0123456789abcdef.dxbc"), &dxbc).unwrap();
        std::fs::write(a.join("notes.txt"), "x").unwrap();
        std::fs::write(
            a.join("engine.log"),
            "/Users/someone/Library/x 12 vmmate-gpu: refusal n=1 ps: pull-model attribute evaluation\n\
             vmmate-gpu: refusal n=10 ps: pull-model attribute evaluation\n\
             vmmate-gpu: refusal n=1 vs: SV_ViewID\n\
             vmmate-gpu: refusal n=3 ps: bad /Users/someone/x.exe C:\\Users\\someone\n\
             vmmate-gpu: refusal n=x garbage\n",
        )
        .unwrap();
        // an over-long line is skipped whole; the next line still counts
        let long = format!(
            "{} vmmate-gpu: refusal n=99 ps: long\nvmmate-gpu: refusal n=5 vs: SV_ViewID\n",
            "x".repeat(70_000)
        );
        std::fs::write(a.join("other.log"), long).unwrap();
        std::fs::write(root.join("loose.dxil"), &wave).unwrap();
        let out = census(&root);
        std::fs::remove_dir_all(&root).unwrap();
        let has = |s: &str| assert!(out.contains(s), "missing {s:?} in:\n{out}");
        has("# DXIL census: 2 titles");
        has("Files directly under the root are not counted");
        has("## title-a");
        has(
            "9 files: 2 distinct DXIL shaders, 1 DXBC (SM 4/5 or layout blobs), 1 MSL, 1 other, 0 over 64 MB",
        );
        has("kinds: cs_6.0 1, ps_6.0 1");
        has(
            "translated (default caps): 1/2; root model: 1/2; verdict differs under caps=next, Apple8+/9+ self-test passes: 0",
        );
        has("| ps: pull-model attribute evaluation | 1 | 00112233aabbccdd |");
        has("| ps: pull-model attribute evaluation | 1 | 10 | yes |");
        has("| vs: SV_ViewID | 0 | 5 | no dumped file |");
        has("| WaveOps | 1 | 0 |");
        has("| ps: bad <path> <path> | 0 | 3 | no dumped file |");
        has("## title-b\n\n0 files: 0 distinct DXIL shaders");
        has("| ps: pull-model attribute evaluation | title-a | 1 | 1 | 10 |");
        // counts, classes and FNV names only
        assert!(!out.contains(root.to_string_lossy().as_ref()));
        assert!(!out.contains("someone") && !out.contains("whatever") && !out.contains("garbage"));
        assert!(!out.contains("kernel void") && !out.contains("ps: long"));
    }
}
