//! Small-shader library batching (`VMMATE_LIB_BATCH=1`, default off; docs/designs/
//! opt-launch-libbatch.md): several translated vertex and pixel shaders compiled as one Metal
//! library instead of one library each, so MTLCompilerService parses the headers and instantiates
//! `metal_stdlib`'s texture templates once per batch (PLA4: library ms about 9 + 54 x texture types +
//! 1.95 x KB; 7 small pixel shaders 496 ms one library each against 85 ms in one).
//!
//! Text and bookkeeping only (no Metal, no clock, no thread): the executor side is vmmate-gpu's
//! (shader.rs `compile_batch`, prewarm.rs library lane).
//!
//! **Merge.** Each member's MSL keeps its own text inside its own namespace, so helper functions,
//! structs and constants of different shaders never clash, and its entry point gets a unique host
//! name (`[[host_name("...")]]`, MSL 2.2) instead of the translator's shared `vs_main` /
//! `ps_main`. The members' leading `#include` lines are hoisted once to the top. A member is
//! [`eligible`] only when that rewrite cannot change what it means: a preamble of includes and
//! `using namespace metal;`, no other preprocessor line (a macro would leak into later members), no
//! function constants (program-wide indices), no host name of its own, no function but its entry
//! and `vmm_` helpers (an unprefixed name would hide `metal::` overloads), and exactly one
//! vertex or fragment entry line naming its entry.
//!
//! **Gate.** Metal's own cache keys a library on its whole source, so a batch is a hit only when
//! the same batch forms again, which timing does not promise. Batching is therefore only worth it
//! while Metal's cache is cold for this app: [`Gate`] opens after [`COLD_SAMPLES`] single compiles
//! that all missed the cache and closes for good at the first hit. The executor recompiles each
//! batched member on its own after the cold phase (backfill), so the next launch finds every
//! shader in Metal's cache under its single-shader source and the gate stays shut.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

/// Most shaders in one library (PLA4 measured 7).
pub const MAX_MEMBERS: usize = 8;
/// Largest member MSL batched: past it the size term dominates and batching saves little.
pub const MAX_MEMBER_BYTES: usize = 16 << 10;
/// Largest merged source: a draw needing one member waits for the whole batch.
pub const MAX_BATCH_BYTES: usize = 64 << 10;
/// Library-lane jobs a batch leader looks through for more members.
pub const SCAN: usize = 32;
/// Single compiles that must all miss Metal's cache before the gate opens.
pub const COLD_SAMPLES: u32 = 2;
/// While the gate is open, one lead in this many compiles alone anyway ([`Gate::lead`]), so a cache
/// that is warm for part of the app can still shut the gate.
pub const PROBE_EVERY: u32 = 4;
/// Longest entry name a member may have.
pub const MAX_ENTRY: usize = 64;
/// Bytes [`merge`] adds per member at most (its namespace lines and host name; the preamble it
/// drops is never smaller than the one it writes), so members that [`fit`] always merge.
pub const MEMBER_OVERHEAD: usize = 160;
/// The prefix every program-scope helper function of the translators carries: a member declaring
/// any other function is refused, since inside its namespace that name would hide every `metal::`
/// overload of the same name from unqualified calls (and an implicit conversion could then call
/// the helper instead).
pub const HELPER_PREFIX: &str = "vmm_";

/// The entry line qualifiers a member may have (the DXBC and DXIL translators' vertex and pixel
/// entry points).
const QUALIFIERS: [&str; 3] = ["vertex ", "fragment ", "[[early_fragment_tests]] fragment "];

/// `VMMATE_LIB_BATCH`: on only for `1`; unset and `0` off. Some(on), or None for any other value
/// (the caller warns and keeps it off).
pub fn parse_switch(v: Option<&str>) -> Option<bool> {
    match v {
        None | Some("0") => Some(false),
        Some("1") => Some(true),
        Some(_) => None,
    }
}

/// A member's text split for the merge.
struct Split<'a> {
    includes: Vec<&'a str>,
    body: &'a str,
    entry_line: usize,
}

fn is_preamble(line: &str) -> bool {
    let l = line.trim();
    l.is_empty()
        || l == "using namespace metal;"
        || (l.starts_with("#include <") && l.ends_with('>'))
}

fn split<'a>(source: &'a str, entry: &str) -> Option<Split<'a>> {
    if source.len() > MAX_MEMBER_BYTES
        || entry.is_empty()
        || entry.len() > MAX_ENTRY
        || !entry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || source.contains("function_constant")
        || source.contains("host_name")
        || source.contains("operator")
    {
        return None;
    }
    let mut includes = Vec::new();
    let mut using = false;
    let mut at = 0;
    for line in source.split_inclusive('\n') {
        if !is_preamble(line) {
            break;
        }
        let l = line.trim();
        if l.starts_with("#include") {
            includes.push(l);
        } else if !l.is_empty() {
            using = true;
        }
        at += line.len();
    }
    let body = &source[at..];
    if !using
        || body.lines().any(|l| l.trim_start().starts_with('#'))
        || !functions_prefixed(body, entry)
    {
        return None;
    }
    let call = format!(" {entry}(");
    let mut entry_line = None;
    for (i, l) in body.lines().enumerate() {
        if !l.contains(&call) {
            continue;
        }
        if entry_line.is_some() || !QUALIFIERS.iter().any(|q| l.starts_with(q)) {
            return None;
        }
        entry_line = Some(i);
    }
    Some(Split {
        includes,
        body,
        entry_line: entry_line?,
    })
}

/// Whether every function `body` declares at program scope is `entry` or a [`HELPER_PREFIX`]
/// helper. A declaration's name is the identifier before its first top-level `(`, before any `=`
/// (a variable's initializer declares nothing); comments are skipped, and anything this cannot
/// read as such a name (an operator, a call at program scope) refuses the member.
fn functions_prefixed(body: &str, entry: &str) -> bool {
    let b = body.as_bytes();
    let (mut braces, mut parens) = (0usize, 0usize);
    let (mut assigned, mut named) = (false, false);
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            b'{' => braces += 1,
            b'}' => {
                braces = braces.saturating_sub(1);
                if braces == 0 {
                    (assigned, named) = (false, false);
                }
            }
            b'(' if braces == 0 => {
                if parens == 0 && !assigned && !named {
                    let head = body[..i].trim_end();
                    let start = head
                        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .map_or(0, |p| p + 1);
                    let name = &head[start..];
                    let helper =
                        name.len() > HELPER_PREFIX.len() && name.starts_with(HELPER_PREFIX);
                    if name != entry && !helper {
                        return false;
                    }
                    named = true;
                }
                parens += 1;
            }
            b')' if braces == 0 => parens = parens.saturating_sub(1),
            b'=' if braces == 0 && parens == 0 => assigned = true,
            b';' if braces == 0 && parens == 0 => (assigned, named) = (false, false),
            _ => {}
        }
        i += 1;
    }
    true
}

/// Whether members whose MSL totals `source_bytes` fit in one batch of `members`.
pub fn fit(source_bytes: usize, members: usize) -> bool {
    members <= MAX_MEMBERS
        && source_bytes.saturating_add(members * MEMBER_OVERHEAD) <= MAX_BATCH_BYTES
}

/// Whether `source` (entry point `entry`) can be batched.
pub fn eligible(source: &str, entry: &str) -> bool {
    split(source, entry).is_some()
}

/// The library function name of member `index` of a batch.
pub fn member_name(index: usize, entry: &str) -> String {
    format!("mvb{index}_{entry}")
}

/// One library's source for `members` (`(msl, entry)`, each [`eligible`]), whose member `i`'s
/// entry point is [`member_name`]`(i, entry)`; None when a member is not eligible, there are
/// fewer than two or more than [`MAX_MEMBERS`], or the result would pass [`MAX_BATCH_BYTES`].
pub fn merge(members: &[(&str, &str)]) -> Option<String> {
    if !(2..=MAX_MEMBERS).contains(&members.len()) {
        return None;
    }
    let splits: Vec<Split<'_>> = members
        .iter()
        .map(|&(s, e)| split(s, e))
        .collect::<Option<_>>()?;
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    for s in &splits {
        for &inc in &s.includes {
            if seen.insert(inc) {
                out.push_str(inc);
                out.push('\n');
            }
        }
    }
    out.push_str("using namespace metal;\n");
    for (i, (s, &(_, entry))) in splits.iter().zip(members).enumerate() {
        out.push_str(&format!("\nnamespace mvb{i} {{\n"));
        for (n, l) in s.body.lines().enumerate() {
            if n == s.entry_line {
                out.push_str(&format!("[[host_name(\"{}\")]] ", member_name(i, entry)));
            }
            out.push_str(l);
            out.push('\n');
        }
        out.push_str(&format!("}} // namespace mvb{i}\n"));
        if out.len() > MAX_BATCH_BYTES {
            return None;
        }
    }
    Some(out)
}

/// Whether Metal's cache is cold for this process (see the module docs): opens after
/// [`COLD_SAMPLES`] single library compiles that all took at least the caller's fast-compile time,
/// shut for good once one was faster (a cache hit).
pub struct Gate {
    state: AtomicU32,
    leads: AtomicU32,
}

const HIT: u32 = 1 << 31;

impl Gate {
    pub const fn new() -> Gate {
        Gate {
            state: AtomicU32::new(0),
            leads: AtomicU32::new(0),
        }
    }

    /// Whether a library-lane job leads a batch: only while the gate is [`open`](Self::open), and
    /// then not one job in [`PROBE_EVERY`], which compiles alone as a probe of Metal's cache (a hit
    /// there shuts the gate through [`observe`](Self::observe)).
    pub fn lead(&self) -> bool {
        self.open() && self.leads.fetch_add(1, Ordering::Relaxed) % PROBE_EVERY != PROBE_EVERY - 1
    }

    /// One single compile of `us` microseconds; `fast_us` is the caller's cache-hit bound.
    pub fn observe(&self, us: u64, fast_us: u64) {
        if us < fast_us {
            self.state.fetch_or(HIT, Ordering::Relaxed);
        } else if self.state.load(Ordering::Relaxed) < COLD_SAMPLES {
            self.state.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Batching may run.
    pub fn open(&self) -> bool {
        let v = self.state.load(Ordering::Relaxed);
        v & HIT == 0 && v >= COLD_SAMPLES
    }

    /// For the line: `open`, `hit` (shut by a cache hit) or `cold` (still sampling).
    pub fn state(&self) -> &'static str {
        let v = self.state.load(Ordering::Relaxed);
        match v {
            _ if v & HIT != 0 => "hit",
            _ if v >= COLD_SAMPLES => "open",
            _ => "cold",
        }
    }
}

impl Default for Gate {
    fn default() -> Self {
        Gate::new()
    }
}

/// The `lib-batch:` line's counters (one line per executor, at the end of the cold phase and at
/// teardown).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Batched libraries compiled.
    pub batches: u64,
    /// Shaders whose function came from a batch.
    pub members: u64,
    /// Batches whose compile failed: their members compiled one library each.
    pub fallbacks: u64,
    /// Time in batched compiles, microseconds.
    pub batch_us: u64,
    /// Single-shader recompiles queued for Metal's cache, and run.
    pub backfill_queued: u64,
    pub backfilled: u64,
}

/// The `lib-batch:` line.
pub fn line(gate: &str, t: &Totals) -> String {
    format!(
        "lib-batch: gate={gate} batches={} members={} fallbacks={} batch_ms={} backfill_queued={} \
         backfilled={}",
        t.batches,
        t.members,
        t.fallbacks,
        t.batch_us / 1000,
        t.backfill_queued,
        t.backfilled
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &str = "#include <metal_stdlib>\nusing namespace metal;\n\nstruct PsIn {\n    float4 c [[user(locn0)]];\n};\nstatic float4 vmm_sat(float4 v) { return saturate(v); }\nfragment float4 ps_main(PsIn in [[stage_in]]) {\n    return vmm_sat(in.c);\n}\n";
    const VS: &str = "#include <metal_stdlib>\n#include <simd/simd.h>\nusing namespace metal;\n\nstruct VsOut {\n    float4 pos [[position]];\n};\nvertex VsOut vs_main(uint vid [[vertex_id]]) {\n    VsOut out;\n    out.pos = float4(float(vid), 0.0, 0.0, 1.0);\n    return out;\n}\n";
    const EARLY: &str = "#include <metal_stdlib>\nusing namespace metal;\n[[early_fragment_tests]] fragment float4 ps_main() {\n    return float4(1.0);\n}\n";

    #[test]
    fn translator_shaped_vertex_and_pixel_shaders_are_eligible() {
        assert!(eligible(PS, "ps_main"));
        assert!(eligible(VS, "vs_main"));
        assert!(eligible(EARLY, "ps_main"));
    }

    #[test]
    fn rewrites_that_could_change_meaning_are_refused() {
        let with = |from: &str, to: &str| PS.replace(from, to);
        // a macro would leak into later members
        assert!(!eligible(
            &with("struct PsIn", "#define X 1\nstruct PsIn"),
            "ps_main"
        ));
        // program-wide function constant indices
        assert!(!eligible(
            &with(
                "struct PsIn",
                "constant bool b [[function_constant(0)]];\nstruct PsIn"
            ),
            "ps_main"
        ));
        assert!(!eligible(
            &with("fragment", "[[host_name(\"x\")]] fragment"),
            "ps_main"
        ));
        // no using directive, or a kernel entry
        assert!(!eligible(&with("using namespace metal;\n", ""), "ps_main"));
        assert!(!eligible(
            &with("fragment float4", "kernel void"),
            "ps_main"
        ));
        // the entry named twice, or not at all
        let twice = format!("{PS}fragment float4 ps_main(float4 c) {{ return c; }}\n");
        assert!(!eligible(&twice, "ps_main"));
        assert!(!eligible(PS, "vs_main"));
        assert!(!eligible(PS, "ps main"));
        assert!(!eligible(PS, ""));
        let big = with("struct PsIn", &"// pad\n".repeat(MAX_MEMBER_BYTES / 7));
        assert!(!eligible(&big, "ps_main"));
        let long = "p".repeat(MAX_ENTRY + 1);
        assert!(!eligible(&PS.replace("ps_main", &long), &long));
    }

    #[test]
    fn only_prefixed_helpers_may_be_declared() {
        let with = |from: &str, to: &str| PS.replace(from, to);
        // a helper named like a metal:: function would hide its overloads in the namespace
        assert!(!eligible(&with("vmm_sat", "saturate"), "ps_main"));
        assert!(!eligible(&with("vmm_sat", "vmm_"), "ps_main"));
        // a declaration only, an operator, a call at program scope
        assert!(!eligible(
            &with("struct PsIn", "float4 dot4(float4 a);\nstruct PsIn"),
            "ps_main"
        ));
        assert!(!eligible(
            &with(
                "struct PsIn",
                "bool operator==(PsIn a, PsIn b);\nstruct PsIn"
            ),
            "ps_main"
        ));
        // what is fine: initializers, struct members, comments, attributes in parameter lists
        let fine = with(
            "struct PsIn {",
            "constant float4 vmm_k = float4(1.0, 2.0, 3.0, 4.0);\nconstant uint4 vmm_icb[1] = { uint4(1u) };\n/* abs(x) */ // max(a, b)\nstruct Q { float4 v; float4 get() const { return abs(v); } };\nstruct PsIn {",
        );
        assert!(eligible(&fine, "ps_main"), "{fine}");
        assert!(eligible(VS, "vs_main"));
    }

    #[test]
    fn members_that_fit_always_merge() {
        assert!(fit(0, MAX_MEMBERS));
        assert!(!fit(0, MAX_MEMBERS + 1));
        assert!(!fit(MAX_BATCH_BYTES, 2));
        let long = "p".repeat(MAX_ENTRY);
        let ps = PS.replace("ps_main", &long);
        let pad = "// pad\n".repeat((MAX_MEMBER_BYTES - ps.len()) / 8);
        let big = ps.replace("struct PsIn", &(pad + "struct PsIn"));
        let n = (1..=MAX_MEMBERS)
            .rev()
            .find(|&n| fit(n * big.len(), n))
            .unwrap();
        assert!(n >= 2);
        let m = merge(&alloc::vec![(big.as_str(), long.as_str()); n]).unwrap();
        assert!(m.len() <= MAX_BATCH_BYTES);
    }

    #[test]
    fn a_merge_namespaces_each_member_and_names_its_entry() {
        let m = merge(&[(PS, "ps_main"), (VS, "vs_main"), (PS, "ps_main")]).unwrap();
        // includes hoisted once each, before everything else
        assert!(m.starts_with(
            "#include <metal_stdlib>\n#include <simd/simd.h>\nusing namespace metal;\n"
        ));
        assert_eq!(m.matches("#include <metal_stdlib>").count(), 1);
        assert_eq!(m.matches('#').count(), 2);
        for (i, e) in [(0, "ps_main"), (1, "vs_main"), (2, "ps_main")] {
            assert!(m.contains(&format!("namespace mvb{i} {{\n")));
            assert!(m.contains(&format!("}} // namespace mvb{i}\n")));
            let host = format!("[[host_name(\"{}\")]] ", member_name(i, e));
            assert_eq!(m.matches(&host).count(), 1);
        }
        assert!(m.contains(
            "[[host_name(\"mvb0_ps_main\")]] fragment float4 ps_main(PsIn in [[stage_in]]) {"
        ));
        assert!(m.contains("[[host_name(\"mvb1_vs_main\")]] vertex VsOut vs_main("));
        // every member's own text is there, line for line
        assert_eq!(m.matches("static float4 vmm_sat(float4 v)").count(), 2);
        assert_eq!(
            m.matches("    out.pos = float4(float(vid), 0.0, 0.0, 1.0);\n")
                .count(),
            1
        );
        let early = merge(&[(EARLY, "ps_main"), (VS, "vs_main")]).unwrap();
        assert!(
            early.contains("[[host_name(\"mvb0_ps_main\")]] [[early_fragment_tests]] fragment")
        );
    }

    #[test]
    fn merges_outside_the_bounds_are_refused() {
        assert!(merge(&[]).is_none());
        assert!(merge(&[(PS, "ps_main")]).is_none());
        assert!(merge(&[(PS, "ps_main"); MAX_MEMBERS + 1]).is_none());
        assert!(merge(&[(PS, "ps_main"); MAX_MEMBERS]).is_some());
        assert!(merge(&[(PS, "ps_main"), (PS, "vs_main")]).is_none());
        let pad = "// pad\n".repeat((MAX_MEMBER_BYTES - PS.len()) / 8);
        let big = PS.replace("struct PsIn", &(pad + "struct PsIn"));
        assert!(eligible(&big, "ps_main"));
        assert!(merge(&[(big.as_str(), "ps_main"); 5]).is_none());
    }

    #[test]
    fn the_gate_opens_on_cold_compiles_and_shuts_for_good_on_a_hit() {
        let g = Gate::new();
        assert_eq!(g.state(), "cold");
        g.observe(50_000, 2000);
        assert!(!g.open());
        g.observe(9_000, 2000);
        assert!(g.open());
        assert_eq!(g.state(), "open");
        for _ in 0..10 {
            g.observe(80_000, 2000);
        }
        assert!(g.open());
        g.observe(30, 2000);
        assert!(!g.open());
        assert_eq!(g.state(), "hit");
        g.observe(80_000, 2000);
        assert!(!g.open());
        let warm = Gate::new();
        warm.observe(40, 2000);
        warm.observe(90_000, 2000);
        warm.observe(90_000, 2000);
        assert!(!warm.open());
    }

    #[test]
    fn an_open_gate_lets_one_lead_in_four_probe_the_cache() {
        let g = Gate::new();
        assert!(!g.lead(), "never before the gate opens");
        g.observe(50_000, 2000);
        g.observe(50_000, 2000);
        let leads: alloc::vec::Vec<bool> = (0..8).map(|_| g.lead()).collect();
        assert_eq!(
            leads.iter().filter(|&&b| !b).count(),
            8 / PROBE_EVERY as usize
        );
        g.observe(100, 2000);
        assert!((0..8).all(|_| !g.lead()), "a probe's hit shuts it");
    }

    #[test]
    fn the_switch_is_off_unless_1_and_the_line_reads_back() {
        assert_eq!(parse_switch(None), Some(false));
        assert_eq!(parse_switch(Some("0")), Some(false));
        assert_eq!(parse_switch(Some("1")), Some(true));
        assert_eq!(parse_switch(Some("on")), None);
        let t = Totals {
            batches: 3,
            members: 17,
            fallbacks: 1,
            batch_us: 4_200,
            backfill_queued: 17,
            backfilled: 9,
        };
        assert_eq!(
            line("open", &t),
            "lib-batch: gate=open batches=3 members=17 fallbacks=1 batch_ms=4 backfill_queued=17 \
             backfilled=9"
        );
    }
}
