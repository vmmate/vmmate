//! The M-SP1 gate probe (block SP1): what a full render
//! pipeline build costs against Metal 4's unspecialised pipeline plus a specialisation per
//! output state (colour format, blending, write mask), on real translated shader pairs.
//! Opens a Metal device: run it alone, under `scripts/with-lock.sh gpu-tests`.
//!
//! sp1-probe [--corpus DIR]... [--pairs N] [--cache cold|warm|both] [--out FILE] [--dry-run]
//!
//! Corpus directories (searched recursively): DXIL containers (.cso, .dxil: Godot's shaders,
//! VMMATE_GPU_DUMP_MSL dumps) translated with the root binding model as the D3D12 executor
//! does, DXBC (.dxbc: VMMATE_D3D_DUMP's vs-/ps-<hash>.dxbc, e.g. FFXIV) with the slot model
//! as the D3D11 executor does, and MSL (.metal without a .dxil beside it). Without --corpus
//! the in-repo Godot 4.7 sample (crates/vmmate-dxil/tests/corpus) is used. Every pixel shader
//! with a colour output is paired with the vertex shader whose outputs cover its inputs
//! (linkage by [[user(..)]] name and type, the translators' contract), at most N pairs (50).
//!
//! Per pair and cache state, with the libraries compiled on their own (not in the pipeline
//! times): the classic newRenderPipelineStateWithDescriptor:error: per output variant, the
//! MTL4Compiler build with every state given, one unspecialised build and a specialisation per
//! variant; one discarded warm-up pair first (compiler service start-up). Cold: each run renames the entry points with a run-unique suffix, so neither
//! Metal's library cache nor its pipeline cache can answer; warm: the same builds again.
//!
//! stdout: one JSON line per record: "env" (OS, GPU, whether MTL4Compiler is available and
//! why not), "pair", "case" (one pair, cache state and variant), "summary" (medians, the
//! specialisation / full-build ratio, taken per variant where both builds exist, and the gate
//! verdict: pass below 0.25 with every specialisation built, partial below 0.25 with some
//! failing (spec_failure_pct), kill at or above it, unavailable without Metal 4). stderr: a short text summary. Exit 0 when it measured
//! (verdict unavailable included), 1 without a Metal device or a shader pair, 2 on bad usage.
//! On a Mac it opens the GPU: run it under scripts/with-lock.sh gpu-tests. --dry-run only
//! translates and pairs (any OS, no Metal).

// off macOS only --dry-run runs: the measuring half is compiled out
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Vertex,
    Fragment,
}

/// One translated vertex or fragment shader and the stage interface read from its MSL.
#[derive(Clone, Debug)]
struct Shader {
    name: String,
    stage: Stage,
    entry: String,
    source: String,
    /// Vertex inputs: ([[attribute(n)]], MSL type).
    attributes: Vec<(u32, String)>,
    /// Vertex outputs or fragment inputs: ([[user(name)]], MSL type).
    users: Vec<(String, String)>,
    /// Fragment colour outputs: ([[color(n)]], MSL type); dual-source index(1) left out.
    colors: Vec<(u32, String)>,
    /// render_target_array_index / viewport_array_index written (vertex) or read (fragment).
    layers: Vec<&'static str>,
}

/// The stage interface of MSL `source` (`entry`: the translator's entry point, else the first
/// vertex or fragment function), or None for other stages.
fn parse(name: &str, source: &str, entry: Option<&str>) -> Option<Shader> {
    let mut found: Option<(Stage, String)> = None;
    for line in source.lines() {
        let mut t = line.trim_start();
        while let Some(rest) = t.strip_prefix("[[") {
            t = rest.split_once("]]").map_or("", |(_, r)| r).trim_start();
        }
        let stage = if t.starts_with("vertex ") {
            Stage::Vertex
        } else if t.starts_with("fragment ") {
            Stage::Fragment
        } else {
            continue;
        };
        let Some(head) = t.split_once('(').map(|(h, _)| h) else {
            continue;
        };
        let Some(name) = head.split_whitespace().last() else {
            continue;
        };
        if entry.is_none_or(|e| e == name) {
            found = Some((stage, name.to_string()));
            break;
        }
    }
    let (stage, entry) = found?;
    let mut sh = Shader {
        name: name.to_string(),
        stage,
        entry,
        source: source.to_string(),
        attributes: Vec::new(),
        users: Vec::new(),
        colors: Vec::new(),
        layers: Vec::new(),
    };
    for line in source.lines() {
        let mut from = 0;
        while let Some(i) = line[from..].find("[[").map(|i| i + from) {
            let Some(end) = line[i..].find("]]").map(|e| e + i) else {
                break;
            };
            let attr = &line[i + 2..end];
            let decl = line[..i].rsplit([',', '(', ';', '{']).next().unwrap_or("");
            let ty = decl
                .split_whitespace()
                .find(|w| !matches!(*w, "const" | "constant" | "thread" | "device"))
                .unwrap_or("")
                .to_string();
            let arg = |key: &str| {
                attr.split(',')
                    .map(str::trim)
                    .find_map(|a| a.strip_prefix(key)?.strip_prefix('(')?.strip_suffix(')'))
            };
            if let Some(n) = arg("attribute").and_then(|n| n.parse().ok()) {
                sh.attributes.push((n, ty.clone()));
            }
            if let Some(u) = arg("user") {
                sh.users.push((u.to_string(), ty.clone()));
            }
            if let Some(n) = arg("color").and_then(|n| n.parse().ok())
                && !attr.contains("index(1)")
            {
                sh.colors.push((n, ty.clone()));
            }
            for l in ["render_target_array_index", "viewport_array_index"] {
                if attr.split(',').any(|a| a.trim() == l) && !sh.layers.contains(&l) {
                    sh.layers.push(l);
                }
            }
            from = end + 2;
        }
    }
    let by_key = |a: &(u32, String), b: &(u32, String)| a.0.cmp(&b.0);
    sh.attributes.sort_by(by_key);
    sh.attributes.dedup_by(|a, b| a.0 == b.0);
    sh.colors.sort_by(by_key);
    sh.colors.dedup_by(|a, b| a.0 == b.0);
    sh.users.sort();
    sh.users.dedup();
    Some(sh)
}

/// `source` with the entry point renamed to `<entry>_<tag>` (the cold-cache nonce): only a
/// call or definition (`entry(`) after a non-identifier character changes.
fn with_nonce(source: &str, entry: &str, tag: &str) -> (String, String) {
    let renamed = format!("{entry}_{tag}");
    let pat = format!("{entry}(");
    let mut out = String::with_capacity(source.len() + 32);
    let mut rest = source;
    while let Some(i) = rest.find(&pat) {
        let ident_before = rest[..i]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        out.push_str(&rest[..i]);
        out.push_str(if ident_before { entry } else { &renamed });
        out.push('(');
        rest = &rest[i + pat.len()..];
    }
    out.push_str(rest);
    (out, renamed)
}

/// Shader pairs to measure: every fragment shader with a colour output whose inputs some
/// vertex shader's outputs cover, with its own vertex shader (same directory and file name up
/// to the first '-': `HelloTexture-VSMain.cso`) or else the tightest one (fewest extra
/// outputs, then the same directory, then the name); at most `max`, spread evenly.
fn pairs(shaders: &[Shader], max: usize) -> Vec<(usize, usize)> {
    let dir = |s: &Shader| Path::new(&s.name).parent().map(Path::to_path_buf);
    let stem = |s: &Shader| {
        let file = Path::new(&s.name)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("");
        file.split('-').next().unwrap_or("").to_string()
    };
    let mut out = Vec::new();
    for (pi, ps) in shaders.iter().enumerate() {
        if ps.stage != Stage::Fragment || ps.colors.is_empty() {
            continue;
        }
        let best = shaders
            .iter()
            .enumerate()
            .filter(|(_, vs)| {
                vs.stage == Stage::Vertex
                    && ps.users.iter().all(|u| vs.users.contains(u))
                    && ps.layers.iter().all(|l| vs.layers.contains(l))
            })
            .min_by_key(|(_, vs)| {
                (
                    stem(vs) != stem(ps) || dir(vs) != dir(ps),
                    vs.users.len() - ps.users.len(),
                    dir(vs) != dir(ps),
                    &vs.name,
                )
            });
        if let Some((vi, _)) = best {
            out.push((vi, pi));
        }
    }
    if out.len() > max {
        let step = out.len() as f64 / max as f64;
        out = (0..max).map(|i| out[(i as f64 * step) as usize]).collect();
    }
    out
}

/// A shader's colour output class: the attachment format must match it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Float,
    Uint,
    Sint,
}

fn class_of(ty: &str) -> Class {
    if ty.starts_with("uint") || ty.starts_with("ushort") || ty.starts_with("uchar") {
        Class::Uint
    } else if ty.starts_with("int") || ty.starts_with("short") || ty.starts_with("char") {
        Class::Sint
    } else {
        Class::Float
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fmt {
    Rgba8Unorm,
    Bgra8Unorm,
    Rgba16Float,
    Rgb10a2Unorm,
    Rgba8Uint,
    Rgba16Uint,
    R32Uint,
    Rgba32Uint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlendKind {
    Off,
    Alpha,
    Additive,
    Premultiplied,
}

/// One output state: every colour slot the shader writes gets the float or integer format
/// (signed integer outputs the signed twin), float slots the blend, all slots the mask.
#[derive(Clone, Copy, Debug)]
struct Variant {
    name: &'static str,
    float: Fmt,
    int: Fmt,
    blend: BlendKind,
    /// MTLColorWriteMask bits (R 8, G 4, B 2, A 1).
    mask: u8,
}

const VARIANTS: [Variant; 8] = [
    Variant {
        name: "rgba8-opaque",
        float: Fmt::Rgba8Unorm,
        int: Fmt::Rgba8Uint,
        blend: BlendKind::Off,
        mask: 15,
    },
    Variant {
        name: "rgba8-alpha",
        float: Fmt::Rgba8Unorm,
        int: Fmt::Rgba8Uint,
        blend: BlendKind::Alpha,
        mask: 15,
    },
    Variant {
        name: "rgba8-additive",
        float: Fmt::Rgba8Unorm,
        int: Fmt::Rgba16Uint,
        blend: BlendKind::Additive,
        mask: 15,
    },
    Variant {
        name: "bgra8-alpha",
        float: Fmt::Bgra8Unorm,
        int: Fmt::Rgba16Uint,
        blend: BlendKind::Alpha,
        mask: 15,
    },
    Variant {
        name: "rgba16f-opaque",
        float: Fmt::Rgba16Float,
        int: Fmt::R32Uint,
        blend: BlendKind::Off,
        mask: 15,
    },
    Variant {
        name: "rgba16f-premul",
        float: Fmt::Rgba16Float,
        int: Fmt::Rgba32Uint,
        blend: BlendKind::Premultiplied,
        mask: 15,
    },
    Variant {
        name: "rgb10a2-opaque",
        float: Fmt::Rgb10a2Unorm,
        int: Fmt::Rgba8Uint,
        blend: BlendKind::Off,
        mask: 15,
    },
    Variant {
        name: "rgba8-mask-rgb",
        float: Fmt::Rgba8Unorm,
        int: Fmt::Rgba8Uint,
        blend: BlendKind::Off,
        mask: 14,
    },
];

/// Every vertex and fragment shader under `dir`, and one line per file skipped.
fn load(dir: &Path, out: &mut Vec<Shader>, skipped: &mut Vec<String>) {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            skipped.push(format!("{}: not a readable directory", d.display()));
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                files.push(p);
            }
        }
    }
    files.sort();
    for p in files {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        let file = p.file_name().and_then(|f| f.to_str()).unwrap_or("");
        let name = p.display().to_string();
        let translated = match ext {
            "cso" | "dxil" => match std::fs::read(&p) {
                Ok(b) => translate_dxil(&b).map(|(src, entry)| (src, Some(entry))),
                Err(e) => Err(e.to_string()),
            },
            "dxbc" if !file.starts_with("layout") => match std::fs::read(&p) {
                Ok(b) => vmmate_dxbc::msl::translate(&b)
                    .map(|t| (t.source, Some(t.entry.to_string())))
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            },
            "metal" if !p.with_extension("dxil").exists() => std::fs::read_to_string(&p)
                .map(|s| (s, None))
                .map_err(|e| e.to_string()),
            _ => continue,
        };
        match translated {
            Ok((src, entry)) => {
                if let Some(sh) = parse(&name, &src, entry.as_deref()) {
                    out.push(sh);
                }
            }
            Err(e) => skipped.push(format!("{name}: {e}")),
        }
    }
}

/// DXIL to MSL with the root binding model (the D3D12 executor's; the root signature from the
/// container, else synthesised from the shader's resources).
fn translate_dxil(bytes: &[u8]) -> Result<(String, String), String> {
    let c = vmmate_dxil::container::Container::parse(bytes).map_err(|e| e.to_string())?;
    let layout = match c.root_signature() {
        Some(r) => vmmate_dxil::rootsig::parse_rts0(r).map_err(|e| e.to_string())?,
        None => vmmate_dxil::rootsig::synthesize(
            &vmmate_dxil::parse(bytes).map_err(|e| e.to_string())?.info,
        ),
    };
    let opts = vmmate_dxil::Options {
        binding: vmmate_dxil::msl::Binding::Root(layout),
        ..Default::default()
    };
    let t = vmmate_dxil::translate(bytes, &opts).map_err(|e| e.to_string())?;
    Ok((t.source, t.entry))
}

/// A JSON string literal.
fn js(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A JSON number with 3 decimals, or null.
fn jn(v: Option<f64>) -> String {
    v.filter(|v| v.is_finite())
        .map_or("null".into(), |v| format!("{v:.3}"))
}

fn quantile(v: &[f64], q: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    Some(s[((s.len() - 1) as f64 * q).round() as usize])
}

/// The gate bar: specialisation below 25 % of a full pipeline build.
const BAR: f64 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cache {
    Cold,
    Warm,
}

impl Cache {
    fn name(self) -> &'static str {
        match self {
            Cache::Cold => "cold",
            Cache::Warm => "warm",
        }
    }
}

struct Args {
    corpus: Vec<PathBuf>,
    pairs: usize,
    caches: Vec<Cache>,
    out: Option<PathBuf>,
    dry_run: bool,
}

fn args() -> Result<Args, String> {
    let mut a = Args {
        corpus: Vec::new(),
        pairs: 50,
        caches: vec![Cache::Cold, Cache::Warm],
        out: None,
        dry_run: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--corpus" => a.corpus.push(PathBuf::from(value()?)),
            "--pairs" => {
                a.pairs = value()?
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("--pairs takes a positive count")?;
            }
            "--cache" => {
                a.caches = match value()?.as_str() {
                    "cold" => vec![Cache::Cold],
                    "warm" => vec![Cache::Warm],
                    "both" => vec![Cache::Cold, Cache::Warm],
                    v => return Err(format!("--cache {v}: cold, warm or both")),
                };
            }
            "--out" => a.out = Some(PathBuf::from(value()?)),
            "--dry-run" => a.dry_run = true,
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown argument {arg}")),
        }
    }
    if a.corpus.is_empty() {
        a.corpus
            .push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vmmate-dxil/tests/corpus"));
    }
    Ok(a)
}

/// JSON lines to stdout and, with --out, to a file.
struct Sink(Option<std::fs::File>);

impl Sink {
    fn line(&mut self, s: &str) {
        use std::io::Write;
        println!("{s}");
        if let Some(f) = &mut self.0 {
            let _ = writeln!(f, "{s}");
        }
    }
}

fn main() {
    let a = match args() {
        Ok(a) => a,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("sp1-probe: {e}");
            }
            eprintln!(
                "usage: sp1-probe [--corpus DIR]... [--pairs N] [--cache cold|warm|both] [--out FILE] [--dry-run]"
            );
            std::process::exit(2);
        }
    };
    let mut shaders = Vec::new();
    let mut skipped = Vec::new();
    for d in &a.corpus {
        load(d, &mut shaders, &mut skipped);
    }
    let chosen = pairs(&shaders, a.pairs);
    let mut sink = Sink(a.out.as_ref().map(|p| {
        std::fs::File::create(p).unwrap_or_else(|e| {
            eprintln!("sp1-probe: {}: {e}", p.display());
            std::process::exit(2);
        })
    }));
    let (vs, fs) = shaders.iter().fold((0, 0), |(v, f), s| match s.stage {
        Stage::Vertex => (v + 1, f),
        Stage::Fragment => (v, f + 1),
    });
    eprintln!(
        "sp1-probe: {vs} vertex and {fs} fragment shaders, {} skipped, {} pairs",
        skipped.len(),
        chosen.len()
    );
    if a.dry_run {
        for (vi, pi) in &chosen {
            let (v, p) = (&shaders[*vi], &shaders[*pi]);
            sink.line(&format!(
                "{{\"kind\":\"pair-plan\",\"vs\":{},\"ps\":{},\"links\":{},\"colors\":{},\"attributes\":{}}}",
                js(&v.name),
                js(&p.name),
                p.users.len(),
                p.colors.len(),
                v.attributes.len()
            ));
        }
        for s in &skipped {
            sink.line(&format!("{{\"kind\":\"skipped\",\"why\":{}}}", js(s)));
        }
        return;
    }
    if chosen.is_empty() {
        eprintln!("sp1-probe: no vertex/fragment pair in the corpus");
        std::process::exit(1);
    }
    #[cfg(target_os = "macos")]
    metal::run(&a, &shaders, &chosen, &mut sink);
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("sp1-probe: measuring needs macOS and Metal; only --dry-run runs here");
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod metal {
    use super::*;
    use std::time::Instant;
    use vmmate_metal::{
        AttachmentBlend, Blend, BlendFactor, BlendOp, Device, Library, Mtl4Compiler,
        Mtl4PipelineDesc, PipelineDesc, PixelFormat, Pool, VertexAttribute, VertexFormat,
        VertexLayout,
    };

    fn sysctl(name: &std::ffi::CStr) -> String {
        let mut buf = [0u8; 128];
        let mut len = buf.len();
        // SAFETY: NUL-terminated name; buf/len describe a writable buffer; no new value.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return String::new();
        }
        String::from_utf8_lossy(&buf[..len.min(buf.len())])
            .trim_end_matches('\0')
            .to_string()
    }

    fn pixel(f: Fmt, class: Class) -> PixelFormat {
        match (f, class) {
            (Fmt::Rgba8Unorm, _) => PixelFormat::Rgba8Unorm,
            (Fmt::Bgra8Unorm, _) => PixelFormat::Bgra8Unorm,
            (Fmt::Rgba16Float, _) => PixelFormat::Rgba16Float,
            (Fmt::Rgb10a2Unorm, _) => PixelFormat::Rgb10a2Unorm,
            (Fmt::Rgba8Uint, Class::Sint) => PixelFormat::Rgba8Sint,
            (Fmt::Rgba8Uint, _) => PixelFormat::Rgba8Uint,
            (Fmt::Rgba16Uint, Class::Sint) => PixelFormat::Rgba16Sint,
            (Fmt::Rgba16Uint, _) => PixelFormat::Rgba16Uint,
            (Fmt::R32Uint, Class::Sint) => PixelFormat::R32Sint,
            (Fmt::R32Uint, _) => PixelFormat::R32Uint,
            (Fmt::Rgba32Uint, Class::Sint) => PixelFormat::Rgba32Sint,
            (Fmt::Rgba32Uint, _) => PixelFormat::Rgba32Uint,
        }
    }

    fn blend(k: BlendKind) -> Option<Blend> {
        let b = |src, dst, src_alpha, dst_alpha| Blend {
            src,
            dst,
            op: BlendOp::Add,
            src_alpha,
            dst_alpha,
            op_alpha: BlendOp::Add,
        };
        use BlendFactor::*;
        match k {
            BlendKind::Off => None,
            BlendKind::Alpha => Some(b(
                SourceAlpha,
                OneMinusSourceAlpha,
                One,
                OneMinusSourceAlpha,
            )),
            BlendKind::Additive => Some(b(One, One, One, One)),
            BlendKind::Premultiplied => Some(b(One, OneMinusSourceAlpha, One, OneMinusSourceAlpha)),
        }
    }

    /// The colour slots and their blends for variant `v` of fragment shader `ps`.
    fn outputs(ps: &Shader, v: &Variant) -> (Vec<Option<PixelFormat>>, Vec<AttachmentBlend>) {
        let n = ps
            .colors
            .iter()
            .map(|c| c.0 as usize + 1)
            .max()
            .unwrap_or(0)
            .min(8);
        let mut colors = vec![None; n];
        let mut blends = vec![AttachmentBlend::default(); n];
        for (slot, ty) in &ps.colors {
            let (slot, class) = (*slot as usize, class_of(ty));
            if slot >= n {
                continue;
            }
            let float = class == Class::Float;
            colors[slot] = Some(pixel(if float { v.float } else { v.int }, class));
            blends[slot] = AttachmentBlend {
                blend: if float { blend(v.blend) } else { None },
                write_mask: v.mask,
            };
        }
        (colors, blends)
    }

    /// The vertex shader's inputs from buffer 0, 16 bytes apart (formats by MSL type).
    fn vertex_input(vs: &Shader) -> (Vec<VertexAttribute>, Vec<VertexLayout>) {
        let attrs: Vec<VertexAttribute> = vs
            .attributes
            .iter()
            .filter(|(loc, _)| *loc < 31)
            .enumerate()
            .map(|(i, (loc, ty))| {
                let n = ty
                    .chars()
                    .last()
                    .and_then(|c| c.to_digit(10))
                    .unwrap_or(1)
                    .clamp(1, 4);
                // MTLVertexFormat: Float..Float4 28-31, Int..Int4 32-35, UInt..UInt4 36-39,
                // Half 53, Half2..Half4 25-27
                let n = n as usize;
                let format = match class_of(ty) {
                    Class::Uint => 35 + n,
                    Class::Sint => 31 + n,
                    Class::Float if ty.starts_with("half") && n == 1 => 53,
                    Class::Float if ty.starts_with("half") => 23 + n,
                    Class::Float => 27 + n,
                };
                VertexAttribute {
                    location: *loc,
                    format: VertexFormat(format),
                    buffer: 0,
                    offset: 16 * i as u32,
                }
            })
            .collect();
        let layouts = if attrs.is_empty() {
            Vec::new()
        } else {
            vec![VertexLayout {
                buffer: 0,
                stride: 16 * attrs.len() as u32,
                instance_step_rate: 0,
            }]
        };
        (attrs, layouts)
    }

    fn timed<T>(f: impl FnOnce() -> T) -> (T, f64) {
        let t = Instant::now();
        let r = f();
        (r, t.elapsed().as_secs_f64() * 1e3)
    }

    fn short(e: &str) -> String {
        let line = e
            .lines()
            .find(|l| l.contains("error"))
            .unwrap_or_else(|| e.lines().next().unwrap_or(""));
        line.chars().take(240).collect()
    }

    /// The libraries of one path (classic, MTL4 full or MTL4 unspecialised): renamed with
    /// `tag`, compiled by `compile`; the time is both compiles.
    fn libraries(
        vs: &Shader,
        ps: &Shader,
        tag: &str,
        compile: &dyn Fn(&str) -> Result<Library, String>,
    ) -> Result<(Library, String, Library, String, f64), String> {
        let (vsrc, ventry) = with_nonce(&vs.source, &vs.entry, tag);
        let (psrc, pentry) = with_nonce(&ps.source, &ps.entry, tag);
        let (vl, t1) = timed(|| compile(&vsrc));
        let vl = vl.map_err(|e| format!("vertex library: {}", short(&e)))?;
        let (pl, t2) = timed(|| compile(&psrc));
        let pl = pl.map_err(|e| format!("fragment library: {}", short(&e)))?;
        Ok((vl, ventry, pl, pentry, t1 + t2))
    }

    #[derive(Default)]
    struct PassResult {
        classic: Vec<Option<f64>>,
        full: Vec<Option<f64>>,
        spec: Vec<Option<f64>>,
        unspec: Option<f64>,
        classic_lib: Option<f64>,
        mtl4_lib: Option<f64>,
        errors: Vec<String>,
    }

    fn pass(
        dev: &Device,
        compiler: Option<&Mtl4Compiler>,
        vs: &Shader,
        ps: &Shader,
        tag: &str,
    ) -> PassResult {
        let _pool = Pool::new();
        let mut r = PassResult {
            classic: vec![None; VARIANTS.len()],
            full: vec![None; VARIANTS.len()],
            spec: vec![None; VARIANTS.len()],
            ..Default::default()
        };
        let (attrs, layouts) = vertex_input(vs);
        let outs: Vec<_> = VARIANTS.iter().map(|v| outputs(ps, v)).collect();
        let classic_compile = |s: &str| dev.compile(s);
        match libraries(vs, ps, &format!("c{tag}"), &classic_compile) {
            Err(e) => r.errors.push(format!("classic {e}")),
            Ok((vl, ve, pl, pe, t)) => {
                r.classic_lib = Some(t);
                match (vl.function(&ve), pl.function(&pe)) {
                    (Ok(vf), Ok(pf)) => {
                        for (i, (colors, blend)) in outs.iter().enumerate() {
                            let (p, t) = timed(|| {
                                dev.new_render_pipeline(&PipelineDesc {
                                    vertex: &vf,
                                    fragment: Some(&pf),
                                    colors,
                                    depth: None,
                                    blend,
                                    alpha_to_coverage: false,
                                    samples: 1,
                                    input_primitive: None,
                                    attributes: &attrs,
                                    layouts: &layouts,
                                })
                            });
                            match p {
                                Ok(_) => r.classic[i] = Some(t),
                                Err(e) => r.errors.push(format!(
                                    "classic {}: {}",
                                    VARIANTS[i].name,
                                    short(&e)
                                )),
                            }
                        }
                    }
                    (Err(e), _) | (_, Err(e)) => r.errors.push(format!("classic {e}")),
                }
            }
        }
        let Some(c) = compiler else { return r };
        let mtl4_compile = |s: &str| c.compile(s);
        match libraries(vs, ps, &format!("f{tag}"), &mtl4_compile) {
            Err(e) => r.errors.push(format!("mtl4 full {e}")),
            Ok((vl, ve, pl, pe, t)) => {
                r.mtl4_lib = Some(t);
                for (i, (colors, blend)) in outs.iter().enumerate() {
                    let d = Mtl4PipelineDesc {
                        vertex: (&vl, &ve),
                        fragment: Some((&pl, &pe)),
                        colors,
                        blend,
                        samples: 1,
                        alpha_to_coverage: false,
                        input_primitive: None,
                        attributes: &attrs,
                        layouts: &layouts,
                    };
                    match timed(|| c.new_render_pipeline(&d)) {
                        (Ok(_), t) => r.full[i] = Some(t),
                        (Err(e), _) => {
                            r.errors
                                .push(format!("mtl4 full {}: {}", VARIANTS[i].name, short(&e)))
                        }
                    }
                }
            }
        }
        match libraries(vs, ps, &format!("u{tag}"), &mtl4_compile) {
            Err(e) => r.errors.push(format!("mtl4 unspecialized {e}")),
            Ok((vl, ve, pl, pe, _)) => {
                let d = |i: usize| Mtl4PipelineDesc {
                    vertex: (&vl, &ve),
                    fragment: Some((&pl, &pe)),
                    colors: &outs[i].0,
                    blend: &outs[i].1,
                    samples: 1,
                    alpha_to_coverage: false,
                    input_primitive: None,
                    attributes: &attrs,
                    layouts: &layouts,
                };
                match timed(|| c.new_unspecialized_pipeline(&d(0))) {
                    (Err(e), _) => r.errors.push(format!("mtl4 unspecialized: {}", short(&e))),
                    (Ok(base), t) => {
                        r.unspec = Some(t);
                        for (i, v) in VARIANTS.iter().enumerate() {
                            match timed(|| c.specialize(&d(i), &base)) {
                                (Ok(_), t) => r.spec[i] = Some(t),
                                (Err(e), _) => {
                                    r.errors
                                        .push(format!("specialize {}: {}", v.name, short(&e)))
                                }
                            }
                        }
                    }
                }
            }
        }
        r
    }

    fn median(v: &[Option<f64>]) -> Option<f64> {
        quantile(&v.iter().flatten().copied().collect::<Vec<_>>(), 0.5)
    }

    #[derive(Default)]
    struct Totals {
        pairs: usize,
        measured: usize,
        classic: Vec<f64>,
        full: Vec<f64>,
        spec: Vec<f64>,
        unspec: Vec<f64>,
        ratios: Vec<f64>,
        amortised: (f64, f64),
        spec_failures: [usize; VARIANTS.len()],
    }

    pub fn run(a: &Args, shaders: &[Shader], chosen: &[(usize, usize)], sink: &mut Sink) {
        let Some(dev) = Device::system_default() else {
            sink.line("{\"kind\":\"env\",\"error\":\"no Metal device\"}");
            eprintln!("sp1-probe: no Metal device");
            std::process::exit(1);
        };
        let caps = dev.gpu_caps();
        let compiler = dev.new_mtl4_compiler();
        let os = sysctl(c"kern.osproductversion");
        let build = sysctl(c"kern.osversion");
        let chip = sysctl(c"machdep.cpu.brand_string");
        sink.line(&format!(
            "{{\"kind\":\"env\",\"os\":{},\"os_build\":{},\"chip\":{},\"gpu\":{},\"apple_family\":{},\"metal3\":{},\"metal4_family\":{},\"mtl4_compiler\":{},\"mtl4_reason\":{},\"pairs\":{},\"variants\":{},\"bar\":{BAR}}}",
            js(&os),
            js(&build),
            js(&chip),
            js(&dev.name()),
            caps.apple_family,
            caps.metal3,
            caps.metal4,
            js(if compiler.is_ok() { "available" } else { "unavailable" }),
            compiler.as_ref().err().map_or("null".into(), |e| js(e)),
            chosen.len(),
            VARIANTS.len()
        ));
        let compiler = compiler.ok();
        let run_tag = format!(
            "{:x}{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
            std::process::id()
        );
        let mut totals: Vec<(Cache, Totals)> =
            a.caches.iter().map(|c| (*c, Totals::default())).collect();
        if let Some((vi, pi)) = chosen.first() {
            // discarded: the compiler service's and MTL4Compiler's one-time start-up
            pass(
                &dev,
                compiler.as_ref(),
                &shaders[*vi],
                &shaders[*pi],
                &format!("{run_tag}_warmup"),
            );
        }
        for (n, (vi, pi)) in chosen.iter().enumerate() {
            let (vs, ps) = (&shaders[*vi], &shaders[*pi]);
            let tag = format!("{run_tag}_{n}");
            let warm_only = a.caches == [Cache::Warm];
            if warm_only {
                pass(&dev, compiler.as_ref(), vs, ps, &tag);
            }
            for (cache, tot) in &mut totals {
                let r = pass(&dev, compiler.as_ref(), vs, ps, &tag);
                let pair = format!("{} <- {}", ps.name, vs.name);
                for (i, v) in VARIANTS.iter().enumerate() {
                    let ratio = r.spec[i].zip(r.classic[i]).map(|(s, c)| s / c);
                    sink.line(&format!(
                        "{{\"kind\":\"case\",\"pair\":{},\"cache\":\"{}\",\"variant\":\"{}\",\"classic_ms\":{},\"mtl4_full_ms\":{},\"spec_ms\":{},\"spec_over_classic\":{}}}",
                        js(&pair),
                        cache.name(),
                        v.name,
                        jn(r.classic[i]),
                        jn(r.full[i]),
                        jn(r.spec[i]),
                        jn(ratio)
                    ));
                    if compiler.is_some() && r.spec[i].is_none() {
                        tot.spec_failures[i] += 1;
                    }
                }
                let (mc, ms) = (median(&r.classic), median(&r.spec));
                let per_variant: Vec<Option<f64>> = r
                    .spec
                    .iter()
                    .zip(&r.classic)
                    .map(|(s, c)| s.zip(*c).map(|(s, c)| s / c))
                    .collect();
                let ratio = median(&per_variant);
                sink.line(&format!(
                    "{{\"kind\":\"pair\",\"pair\":{},\"cache\":\"{}\",\"classic_lib_ms\":{},\"mtl4_lib_ms\":{},\"classic_median_ms\":{},\"mtl4_full_median_ms\":{},\"unspec_ms\":{},\"spec_median_ms\":{},\"spec_over_classic\":{},\"errors\":[{}]}}",
                    js(&pair),
                    cache.name(),
                    jn(r.classic_lib),
                    jn(r.mtl4_lib),
                    jn(mc),
                    jn(median(&r.full)),
                    jn(r.unspec),
                    jn(ms),
                    jn(ratio),
                    r.errors.iter().map(|e| js(e)).collect::<Vec<_>>().join(",")
                ));
                tot.pairs += 1;
                tot.classic.extend(r.classic.iter().flatten());
                tot.full.extend(r.full.iter().flatten());
                tot.spec.extend(r.spec.iter().flatten());
                tot.unspec.extend(r.unspec);
                if let Some(x) = ratio {
                    tot.measured += 1;
                    tot.ratios.push(x);
                }
                if let Some(u) = r.unspec
                    && r.spec.iter().chain(&r.classic).all(Option::is_some)
                {
                    tot.amortised.0 += u + r.spec.iter().flatten().sum::<f64>();
                    tot.amortised.1 += r.classic.iter().flatten().sum::<f64>();
                }
            }
            eprint!("\rsp1-probe: pair {}/{}", n + 1, chosen.len());
        }
        eprintln!();
        for (cache, t) in &totals {
            let median_ratio = quantile(&t.ratios, 0.5);
            let all_failed: Vec<&str> = VARIANTS
                .iter()
                .zip(t.spec_failures)
                .filter(|(_, f)| t.pairs > 0 && *f == t.pairs)
                .map(|(v, _)| v.name)
                .collect();
            let failures: usize = t.spec_failures.iter().sum();
            let failure_pct = 100.0 * failures as f64 / (t.pairs * VARIANTS.len()).max(1) as f64;
            let verdict = match median_ratio {
                _ if compiler.is_none() => "unavailable",
                Some(r) if r < BAR && failures == 0 => "pass",
                Some(r) if r < BAR => "partial",
                Some(_) => "kill",
                None => "no-data",
            };
            let amortised = (t.amortised.1 > 0.0).then(|| t.amortised.0 / t.amortised.1);
            sink.line(&format!(
                "{{\"kind\":\"summary\",\"cache\":\"{}\",\"pairs\":{},\"pairs_measured\":{},\"classic_median_ms\":{},\"classic_p90_ms\":{},\"mtl4_full_median_ms\":{},\"unspec_median_ms\":{},\"spec_median_ms\":{},\"spec_p90_ms\":{},\"spec_over_classic_median\":{},\"spec_over_classic_p90\":{},\"amortised_ratio\":{},\"spec_failures\":{{{}}},\"spec_failure_pct\":{},\"variants_never_specialised\":[{}],\"bar\":{BAR},\"verdict\":\"{verdict}\"}}",
                cache.name(),
                t.pairs,
                t.measured,
                jn(quantile(&t.classic, 0.5)),
                jn(quantile(&t.classic, 0.9)),
                jn(quantile(&t.full, 0.5)),
                jn(quantile(&t.unspec, 0.5)),
                jn(quantile(&t.spec, 0.5)),
                jn(quantile(&t.spec, 0.9)),
                jn(median_ratio),
                jn(quantile(&t.ratios, 0.9)),
                jn(amortised),
                VARIANTS
                    .iter()
                    .zip(t.spec_failures)
                    .map(|(v, f)| format!("\"{}\":{f}", v.name))
                    .collect::<Vec<_>>()
                    .join(","),
                jn(Some(failure_pct)),
                all_failed.iter().map(|v| js(v)).collect::<Vec<_>>().join(",")
            ));
            eprintln!(
                "sp1-probe {}: {} pairs, classic {} ms, MTL4 full {} ms, unspecialised {} ms, specialise {} ms; specialise/classic median {} (bar {BAR}): {verdict}",
                cache.name(),
                t.measured,
                jn(quantile(&t.classic, 0.5)),
                jn(quantile(&t.full, 0.5)),
                jn(quantile(&t.unspec, 0.5)),
                jn(quantile(&t.spec, 0.5)),
                jn(median_ratio)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VS: &str = "#include <metal_stdlib>
using namespace metal;
struct VIn { float4 a0 [[attribute(0)]]; uint2 a3 [[attribute(3)]]; };
struct VOut { float4 pos [[position]]; float4 t0 [[user(texcoord0)]]; uint4 i1 [[user(blendindices1)]]; };
[[max_total_threads_per_threadgroup(64)]] vertex VOut vs_main(VIn in [[stage_in]], constant float4* cb [[buffer(16)]]) {
    VOut o; o.pos = in.a0; o.t0 = in.a0; o.i1 = uint4(in.a3, 0, 0); return o;
}
";
    const PS: &str = "#include <metal_stdlib>
using namespace metal;
struct PIn { float4 t0 [[user(texcoord0), center_perspective]]; };
struct POut { float4 c0 [[color(0)]]; uint4 c2 [[color(2)]]; float4 d [[color(0), index(1)]]; };
fragment POut ps_main(PIn in [[stage_in]], float4 fc [[position]]) { POut o; o.c0 = in.t0; o.c2 = 1; o.d = 0; return o; }
";

    #[test]
    fn stage_interfaces_come_from_the_msl() {
        let vs = parse("a/vs", VS, None).unwrap();
        assert_eq!((vs.stage, vs.entry.as_str()), (Stage::Vertex, "vs_main"));
        assert_eq!(vs.attributes, [(0, "float4".into()), (3, "uint2".into())]);
        assert_eq!(
            vs.users,
            [
                ("blendindices1".into(), "uint4".into()),
                ("texcoord0".into(), "float4".into())
            ]
        );
        let ps = parse("a/ps", PS, Some("ps_main")).unwrap();
        assert_eq!(ps.stage, Stage::Fragment);
        assert_eq!(ps.users, [("texcoord0".into(), "float4".into())]);
        assert_eq!(ps.colors, [(0, "float4".into()), (2, "uint4".into())]);
        assert!(
            parse(
                "cs",
                "kernel void cs_main(uint i [[thread_position_in_grid]]) {}",
                None
            )
            .is_none()
        );
        assert!(parse("ps", PS, Some("other")).is_none());
    }

    #[test]
    fn pairs_need_covering_outputs_and_prefer_the_tightest() {
        let vs = parse("a/vs", VS, None).unwrap();
        let mut tight = vs.clone();
        tight.name = "b/vs".into();
        tight.users.retain(|u| u.0 == "texcoord0");
        let mut wrong_type = vs.clone();
        wrong_type.users = vec![("texcoord0".into(), "uint4".into())];
        let ps = parse("a/ps", PS, None).unwrap();
        let mut layered = ps.clone();
        layered.layers.push("render_target_array_index");
        let all = [vs, tight, wrong_type, ps, layered];
        assert_eq!(pairs(&all, 50), [(1, 3)]);
        assert_eq!(pairs(&all, 1).len(), 1);
    }

    #[test]
    fn the_nonce_renames_only_the_entry_point() {
        let src = "float4 vs_main_helper(float4 x);\nvertex VOut vs_main(VIn in) { return xvs_main(vs_main_helper(in.a)); }";
        let (out, entry) = with_nonce(src, "vs_main", "c7");
        assert_eq!(entry, "vs_main_c7");
        assert!(out.contains("vertex VOut vs_main_c7(VIn in)"));
        assert!(out.contains("vs_main_helper(in.a)") && out.contains("xvs_main("));
        assert!(parse("x", &out, Some(&entry)).is_some());
    }

    #[test]
    fn json_and_quantiles() {
        assert_eq!(js("a\"b\\c\n\u{1}"), "\"a\\\"b\\\\c\\n\\u0001\"");
        assert_eq!(jn(Some(1.23456)), "1.235");
        assert_eq!(jn(None), "null");
        assert_eq!(jn(Some(f64::NAN)), "null");
        assert_eq!(quantile(&[3.0, 1.0, 2.0], 0.5), Some(2.0));
        assert_eq!(quantile(&[], 0.5), None);
        assert_eq!(class_of("uint4"), Class::Uint);
        assert_eq!(class_of("int2"), Class::Sint);
        assert_eq!(class_of("half4"), Class::Float);
    }

    #[test]
    fn the_in_repo_godot_sample_translates_and_pairs() {
        let mut shaders = Vec::new();
        let mut skipped = Vec::new();
        load(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vmmate-dxil/tests/corpus/godot47"),
            &mut shaders,
            &mut skipped,
        );
        assert!(skipped.is_empty(), "{skipped:?}");
        assert!(!pairs(&shaders, 50).is_empty());
    }
}
