//! `msl-cost [--all] <dir>...`: a static cost count of the MSL both translators emit for a
//! shader corpus, with block CG1's optimisations off and on (docs/designs/msl-codegen.md).
//! Every `*.dxbc` (vmmate-dxbc, a `VMMATE_D3D_DUMP` directory) and `*.cso` / `*.dxil`
//! (vmmate-dxil: the slot model with SRV buffers, else the D3D12 replay's sequential slot map)
//! under the directories is translated as the executor does at CreateShader. Geometry, hull and
//! domain shaders (translated per draw) and input-layout blobs are skipped.
//!
//! This is not the Metal compiler's output (there is none on Linux): it counts the operations
//! the MSL text spells out. `mem` = texel-buffer reads + `get_width()` queries + scalar word
//! accesses + wide (packed) accesses + constant buffer reads through pointers; `cbref` = reads
//! of sized constant buffer structs (preloadable, not counted in `mem`); `chk` = conditional
//! selects (`?:` and `select(`), `smp` = texture samples, gathers and typed reads, `br` =
//! `if`s, `st` = statements, `minp` = DXBC operands with a min-precision, `dyn` = dynamically
//! indexed `x#` arrays (stack candidates). Per shader with `--all`, else the 25 largest.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use vmmate_dxbc::msl::MslOpt;
use vmmate_dxil::meta::{ResClass, ResKind};

const CONFIGS: [(&str, u8); 5] = [
    ("off", 0),
    ("cb", MslOpt::CB),
    ("srvbuf", MslOpt::SRVBUF),
    ("wide", MslOpt::WIDE),
    ("all", MslOpt::ALL.0),
];

#[derive(Default, Clone, Copy)]
struct Cost {
    tb: u64,
    width: u64,
    word: u64,
    wide: u64,
    cbptr: u64,
    cbref: u64,
    chk: u64,
    smp: u64,
    br: u64,
    st: u64,
}

impl Cost {
    fn mem(&self) -> u64 {
        self.tb + self.width + self.word + self.wide + self.cbptr
    }

    fn add(&mut self, o: &Cost) {
        self.tb += o.tb;
        self.width += o.width;
        self.word += o.word;
        self.wide += o.wide;
        self.cbptr += o.cbptr;
        self.cbref += o.cbref;
        self.chk += o.chk;
        self.smp += o.smp;
        self.br += o.br;
        self.st += o.st;
    }
}

/// Occurrences of `name` followed by `tail` as a whole identifier (not `&name` when `skip_addr`).
fn uses(src: &str, name: &str, tail: &str, skip_addr: bool) -> u64 {
    let pat = format!("{name}{tail}");
    src.match_indices(&pat)
        .filter(|(i, _)| {
            let before = src[..*i].chars().next_back();
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
                && !(skip_addr && before == Some('&'))
        })
        .count() as u64
}

/// The entry function's parameters and kernel-scope declarations, as (declaration, name).
fn decls(src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in src.lines() {
        let l = line.trim();
        let is_entry = [
            "vertex ",
            "fragment ",
            "kernel ",
            "[[early_fragment_tests]]",
            "[[mesh]]",
            "[[object]]",
        ]
        .iter()
        .any(|p| l.starts_with(p));
        if is_entry {
            let Some(open) = l.find('(') else { continue };
            for p in l[open + 1..].trim_end_matches(") {").split(", ") {
                let head = p.split(" [[").next().unwrap_or(p);
                if let Some(name) = head.rsplit([' ', '*', '&']).next() {
                    out.push((head.to_string(), name.to_string()));
                }
            }
        } else if let Some(rest) = l.strip_prefix("threadgroup uint ")
            && let Some(name) = rest.split('[').next()
        {
            out.push((l.to_string(), name.to_string()));
        }
    }
    out
}

fn cost(src: &str) -> Cost {
    let mut c = Cost::default();
    let body = src;
    for (decl, name) in decls(src) {
        if decl.starts_with("texture_buffer<") {
            c.tb += uses(body, &name, ".read(", false);
        } else if decl.starts_with("constant VmmCb") {
            c.cbref += uses(body, &name, ".v[", false);
        } else if decl.starts_with("constant float4 *") || decl.starts_with("constant uint4 *") {
            c.cbptr += uses(body, &name, "[", false);
        } else if decl.starts_with("device uint *")
            || decl.starts_with("device const uint *")
            || decl.starts_with("threadgroup uint ")
        {
            // the declaration itself is one match for threadgroup arrays
            let own = u64::from(decl.starts_with("threadgroup"));
            c.word += uses(body, &name, "[", true).saturating_sub(own);
        }
    }
    c.wide = body.matches(" packed_uint").count() as u64;
    c.width = body.matches(".get_width(").count() as u64;
    c.chk = (body.matches(" ? ").count() + body.matches("select(").count()) as u64;
    c.smp = (body.matches(".sample(").count()
        + body.matches(".sample_compare(").count()
        + body.matches(".gather(").count()
        + body.matches(".gather_compare(").count()
        + body.matches(".read(").count()) as u64
        - c.tb;
    c.br = body.matches("if (").count() as u64;
    c.st = body.lines().filter(|l| l.trim_end().ends_with(';')).count() as u64;
    c
}

/// DXBC operands with a min-precision (none, float16, float2.8, sint16, uint16 = 0..4), and
/// dynamically indexed `x#` reads or writes.
fn dxbc_static(bytes: &[u8], src: &str) -> (u64, u64) {
    let minp = vmmate_dxbc::Container::parse(bytes)
        .ok()
        .and_then(|c| c.program().map(|p| p.to_vec()))
        .and_then(|p| vmmate_dxbc::program::decode(&p).ok())
        .map_or(0, |ins| {
            ins.iter()
                .flat_map(|i| i.operands.iter())
                .filter(|o| o.min_precision != 0)
                .count() as u64
        });
    let dynx = src
        .match_indices("[min(")
        .filter(|(i, _)| {
            let head = &src[..*i];
            let start = head
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .map_or(0, |k| k + 1);
            head[start..].starts_with('x')
        })
        .count() as u64;
    (minp, dynx)
}

/// The D3D12 replay's slot map: each class's ranges at consecutive slots (typed UAVs from 16).
fn sequential_map(bytes: &[u8]) -> Option<Vec<vmmate_dxil::msl::SlotRange>> {
    let s = vmmate_dxil::parse(bytes).ok()?;
    let mut map = Vec::new();
    for class in [
        ResClass::Srv,
        ResClass::Uav,
        ResClass::Cbv,
        ResClass::Sampler,
    ] {
        let (mut next, mut typed) = (0u32, 16u32);
        let mut list = s.info.resources.list(class).to_vec();
        list.sort_by_key(|r| (r.space, r.lower));
        for r in list {
            let count = if r.size == u32::MAX { 8 } else { r.size };
            let apart = class == ResClass::Uav
                && !matches!(r.kind, ResKind::RawBuffer | ResKind::StructuredBuffer);
            let n = if apart { &mut typed } else { &mut next };
            map.push(vmmate_dxil::msl::SlotRange {
                class,
                space: r.space,
                lower: r.lower,
                count,
                slot: *n,
            });
            *n += count;
        }
    }
    Some(map)
}

enum Outcome {
    Costs(Vec<Cost>, u64, u64),
    Skipped(&'static str),
    Failed(String),
}

fn measure(bytes: &[u8]) -> Outcome {
    if vmmate_dxil::is_dxil(bytes) {
        let base = vmmate_dxil::Options {
            srv_buffers: true,
            ..Default::default()
        };
        let base = if vmmate_dxil::translate(bytes, &base).is_ok() {
            base
        } else {
            match sequential_map(bytes) {
                Some(m) => vmmate_dxil::Options {
                    binding: vmmate_dxil::msl::Binding::SlotMap(m),
                    ..base
                },
                None => return Outcome::Failed("parse".into()),
            }
        };
        let mut costs = Vec::new();
        for (_, bits) in CONFIGS {
            let o = vmmate_dxil::Options {
                msl: MslOpt(bits),
                ..base.clone()
            };
            match vmmate_dxil::translate(bytes, &o) {
                Ok(t) => costs.push(cost(&t.source)),
                Err(e) => return Outcome::Failed(e.to_string()),
            }
        }
        return Outcome::Costs(costs, 0, 0);
    }
    let kind = match vmmate_dxbc::Container::parse(bytes) {
        Ok(c) => match c.program().and_then(vmmate_dxbc::program_header) {
            Some(h) => h.kind,
            None => return Outcome::Skipped("input layout"),
        },
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    if !matches!(
        kind,
        vmmate_dxbc::ShaderKind::Vertex
            | vmmate_dxbc::ShaderKind::Pixel
            | vmmate_dxbc::ShaderKind::Compute
    ) {
        return Outcome::Skipped("geometry / tessellation (per draw)");
    }
    let mut costs = Vec::new();
    let mut stat = (0, 0);
    for (i, (_, bits)) in CONFIGS.iter().enumerate() {
        let o = vmmate_dxbc::msl::Options {
            msl: MslOpt(*bits),
            ..Default::default()
        };
        match vmmate_dxbc::msl::translate_with(bytes, o) {
            Ok(t) => {
                if i == 0 {
                    stat = dxbc_static(bytes, &t.source);
                }
                costs.push(cost(&t.source));
            }
            Err(e) => return Outcome::Failed(e.to_string()),
        }
    }
    Outcome::Costs(costs, stat.0, stat.1)
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, out);
        } else if p
            .extension()
            .is_some_and(|x| x == "dxbc" || x == "cso" || x == "dxil")
        {
            out.push(p);
        }
    }
}

fn pct(a: u64, b: u64) -> String {
    if a == 0 {
        "-".into()
    } else {
        format!("{:+.1}%", (b as f64 - a as f64) * 100.0 / a as f64)
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let all = args.iter().any(|a| a == "--all");
    args.retain(|a| a != "--all");
    if args.is_empty() {
        eprintln!("usage: msl-cost [--all] <dir>...");
        std::process::exit(2);
    }
    let mut paths = Vec::new();
    for d in &args {
        files(Path::new(d), &mut paths);
    }
    paths.sort();
    let mut rows = Vec::new();
    let mut skipped: BTreeMap<&str, usize> = BTreeMap::new();
    let mut failed = Vec::new();
    let (mut minp, mut dynx, mut minp_shaders, mut dynx_shaders) = (0u64, 0u64, 0usize, 0usize);
    for p in &paths {
        let Ok(bytes) = std::fs::read(p) else {
            failed.push((p.display().to_string(), "read".to_string()));
            continue;
        };
        match measure(&bytes) {
            Outcome::Costs(c, m, d) => {
                minp += m;
                dynx += d;
                minp_shaders += usize::from(m > 0);
                dynx_shaders += usize::from(d > 0);
                let name = p
                    .file_stem()
                    .map_or(String::new(), |s| s.to_string_lossy().to_string());
                rows.push((name, c));
            }
            Outcome::Skipped(why) => *skipped.entry(why).or_default() += 1,
            Outcome::Failed(e) => failed.push((p.display().to_string(), e)),
        }
    }
    rows.sort_by_key(|(_, c)| std::cmp::Reverse(c[0].mem()));
    println!(
        "shader | mem off | mem cb | mem srvbuf | mem wide | mem all | all vs off | cbref all | chk off -> all | smp | st off -> all"
    );
    println!("---|---|---|---|---|---|---|---|---|---|---");
    for (name, c) in rows.iter().take(if all { usize::MAX } else { 25 }) {
        println!(
            "{name} | {} | {} | {} | {} | {} | {} | {} | {} -> {} | {} | {} -> {}",
            c[0].mem(),
            c[1].mem(),
            c[2].mem(),
            c[3].mem(),
            c[4].mem(),
            pct(c[0].mem(), c[4].mem()),
            c[4].cbref,
            c[0].chk,
            c[4].chk,
            c[0].smp,
            c[0].st,
            c[4].st
        );
    }
    let mut tot = [Cost::default(); 5];
    for (_, c) in &rows {
        for (t, x) in tot.iter_mut().zip(c) {
            t.add(x);
        }
    }
    println!();
    println!(
        "totals over {} shaders | texel-buffer reads | get_width | scalar words | wide | cb via pointer | cb via struct | mem | mem vs off | checks | samples | branches | statements",
        rows.len()
    );
    println!("---|---|---|---|---|---|---|---|---|---|---|---|---");
    for (i, (label, _)) in CONFIGS.iter().enumerate() {
        let t = &tot[i];
        println!(
            "{label} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}",
            t.tb,
            t.width,
            t.word,
            t.wide,
            t.cbptr,
            t.cbref,
            t.mem(),
            pct(tot[0].mem(), t.mem()),
            t.chk,
            t.smp,
            t.br,
            t.st
        );
    }
    println!();
    println!(
        "DXBC min-precision operands: {minp} in {minp_shaders} shaders; dynamically indexed x# accesses: {dynx} in {dynx_shaders} shaders"
    );
    println!("skipped: {skipped:?}");
    println!("failed: {}", failed.len());
    for (p, e) in failed.iter().take(20) {
        println!("  {p}: {e}");
    }
}
