//! Untrusted-input robustness: mutated containers and mutated bitcode must never panic,
//! hang, or allocate without bound; they parse, translate, or fail with an error.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use vmmate_dxil::container::{Container, parse_program};
use vmmate_dxil::{Options, Shader, ir, meta, msl};

/// A memory guard for this test binary: live heap bytes are counted and an allocation that
/// would take them past [`CAP`] fails, so a parser regression that allocates without bound
/// aborts the test at once ("memory allocation of N bytes failed") instead of swapping the
/// host's disk full (2026-10-27: an unbounded signature row count reached 5.5 GB RSS).
struct Guard;

/// Far above what any corpus shader needs (a few MB), far below what hurts the host.
const CAP: usize = 256 << 20;
static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every method forwards to the system allocator with the caller's layout and pointer
// unchanged; the counter only decides whether to forward an allocation at all.
unsafe impl GlobalAlloc for Guard {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if LIVE.fetch_add(l.size(), Ordering::Relaxed) + l.size() > CAP {
            LIVE.fetch_sub(l.size(), Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        // SAFETY: `l` is the caller's valid, non-zero-size layout (GlobalAlloc contract).
        unsafe { System.alloc(l) }
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        // SAFETY: `p` was returned by `alloc`/`realloc` above with layout `l`.
        unsafe { System.dealloc(p, l) }
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let grow = new.saturating_sub(l.size());
        if grow > 0 && LIVE.fetch_add(grow, Ordering::Relaxed) + grow > CAP {
            LIVE.fetch_sub(grow, Ordering::Relaxed);
            return std::ptr::null_mut();
        }
        // SAFETY: `p` came from this allocator with layout `l`; `new` is non-zero.
        let q = unsafe { System.realloc(p, l, new) };
        if q.is_null() {
            LIVE.fetch_sub(grow, Ordering::Relaxed);
        } else if new < l.size() {
            LIVE.fetch_sub(l.size() - new, Ordering::Relaxed);
        }
        q
    }
}

/// The guard counts the whole process's live heap, so tests that run at once share its
/// 256 MiB: one test's large (allowed) working set could fail another's small allocation.
/// Every test here takes this lock first and runs alone.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn alone() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

#[global_allocator]
static GUARD: Guard = Guard;

fn corpus() -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut out = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "cso" || x == "dxil") {
                out.push((p.display().to_string(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    assert!(!out.is_empty(), "no corpus");
    out
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(r: &mut Rng, data: &mut Vec<u8>) {
    let n = 1 + r.below(4);
    for _ in 0..n {
        if data.is_empty() {
            data.push(0);
        }
        match r.below(6) {
            0 => {
                let i = r.below(data.len());
                data[i] ^= 1 << r.below(8);
            }
            1 => {
                let i = r.below(data.len());
                data[i] = r.next() as u8;
            }
            2 => {
                let i = r.below(data.len());
                data.truncate(i);
            }
            3 => {
                let i = r.below(data.len());
                let v = [0x00, 0xff, 0x7f, 0x80][r.below(4)];
                data.insert(i, v);
            }
            4 => {
                // a run of 0xff (huge VBRs, widths, counts)
                let i = r.below(data.len());
                let k = (1 + r.below(8)).min(data.len() - i);
                for b in &mut data[i..i + k] {
                    *b = 0xff;
                }
            }
            _ => {
                let i = r.below(data.len());
                let j = r.below(data.len());
                data.swap(i, j);
            }
        }
    }
}

/// Parse + translate bitcode, ignoring the result.
fn run_bitcode(kind: vmmate_dxil::container::ShaderKind, bc: &[u8]) {
    let Ok(module) = ir::parse_module(bc) else {
        return;
    };
    let Ok(info) = meta::shader_info(&module, kind) else {
        return;
    };
    let sh = Shader {
        kind,
        module,
        info,
        feature_flags: 0,
        digest: vmmate_dxil::container::Digest::Unsigned,
    };
    let t = std::time::Instant::now();
    let _ = msl::translate_shader(&sh, &Options::default());
    // the root model too (heap handles, root parameters), with the shader's own layout
    let layout = vmmate_dxil::rootsig::synthesize(&sh.info);
    let _ = msl::translate_shader(
        &sh,
        &Options {
            binding: msl::Binding::Root(layout),
            ..Default::default()
        },
    );
    check_time(t, bc);
}

/// Per-input time limit: a slow input is a denial of service. Generous for debug builds of
/// the tests (opt-level 3 here) on a loaded host.
fn check_time(t: std::time::Instant, input: &[u8]) {
    let limit = std::time::Duration::from_secs(10);
    if t.elapsed() > limit {
        let path = std::env::temp_dir().join("vmmate-dxil-slow-input.bin");
        let _ = std::fs::write(&path, input);
        panic!(
            "an input took {:?} (kept in {})",
            t.elapsed(),
            path.display()
        );
    }
}

#[test]
fn mutated_bitcode_never_panics() {
    let _alone = alone();
    let iters: usize = std::env::var("VMMATE_DXIL_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for (name, bytes) in corpus() {
        let c = Container::parse(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        let p = c.program().unwrap();
        let kind = p.kind;
        let bc = p.bitcode.to_vec();
        // VMMATE_DXIL_FUZZ_TRACE=<file>: the input being tried is written there first, so a
        // run killed by the OOM killer leaves its culprit behind
        let trace = std::env::var("VMMATE_DXIL_FUZZ_TRACE").ok();
        for _ in 0..iters {
            let mut m = bc.clone();
            mutate(&mut r, &mut m);
            if let Some(t) = &trace {
                std::fs::write(t, &m).unwrap();
            }
            run_bitcode(kind, &m);
        }
    }
}

#[test]
fn mutated_containers_never_panic() {
    let _alone = alone();
    let mut r = Rng(0x1234_5678_9abc_def1);
    for (_, bytes) in corpus() {
        for _ in 0..2000 {
            let mut m = bytes.clone();
            mutate(&mut r, &mut m);
            // most mutations break the digest: clear it so the parser goes deeper
            if m.len() >= 20 && r.below(2) == 0 {
                for b in &mut m[4..20] {
                    *b = 0;
                }
            }
            let _ = vmmate_dxil::translate(&m, &Options::default());
            if let Ok(c) = Container::parse(&m)
                && let Some(d) = c.part(b"DXIL")
            {
                let _ = parse_program(d);
            }
        }
    }
}

#[test]
fn the_memory_guard_refuses_huge_allocations() {
    let _alone = alone();
    let mut v: Vec<u8> = Vec::new();
    assert!(v.try_reserve(CAP + 1).is_err());
    assert!(v.try_reserve(1 << 20).is_ok());
}

#[test]
fn every_truncation_of_one_shader_fails_cleanly() {
    let _alone = alone();
    let (_, bytes) = corpus().into_iter().next().unwrap();
    let c = Container::parse(&bytes).unwrap();
    let p = c.program().unwrap();
    for n in 0..p.bitcode.len() {
        run_bitcode(p.kind, &p.bitcode[..n]);
    }
}

use vmmate_dxil::cfg::{Term, structurize};

/// Control-flow shapes that stress the structurizer: deep chains, wide switches, many loops,
/// nested loops, ladders of diamonds, random graphs. Each must finish quickly (Ok or Err).
#[test]
fn hostile_control_flow_shapes_finish_quickly() {
    let _alone = alone();
    let mut shapes: Vec<(&str, Vec<Term>)> = Vec::new();
    let n = 65536;
    // every block a self-loop then the next (65k loops)
    let mut v: Vec<Term> = (0..n - 1)
        .map(|i| Term::CondBr(i as u32, i as u32 + 1))
        .collect();
    v.push(Term::Return);
    shapes.push(("self loops", v));
    // a switch fanning out to every block, each falling into the next (65k merge children)
    let mut v = vec![Term::Switch(
        1,
        (2..n as u32).map(|i| (i64::from(i), i)).collect(),
    )];
    v.extend((1..n - 1).map(|i| Term::Br(i as u32 + 1)));
    v.push(Term::Return);
    shapes.push(("switch chain", v));
    // a ladder of diamonds (deep nesting of merges)
    let k = 20000u32;
    let mut v = Vec::new();
    for i in 0..k {
        let b = 3 * i;
        v.push(Term::CondBr(b + 1, b + 2));
        v.push(Term::Br(b + 3));
        v.push(Term::Br(b + 3));
    }
    v.push(Term::Return);
    shapes.push(("diamond ladder", v));
    // loops nested 5,000 deep: header i -> header i+1 / exit; innermost back to itself
    let d = 5000u32;
    let mut v = Vec::new();
    for i in 0..d {
        v.push(Term::CondBr(i + 1, 2 * d - i));
    }
    v.push(Term::Br(d - 1));
    for i in 0..d {
        // exit block of loop (d - 1 - i): back to the enclosing header
        let enclosing = d - 1 - i;
        v.push(if enclosing == 0 {
            Term::Return
        } else {
            Term::Br(enclosing - 1)
        });
    }
    shapes.push(("nested loops", v));
    // random graphs
    let mut r = Rng(0xabcdef);
    for _ in 0..200 {
        let m = 1 + r.below(300);
        let v: Vec<Term> = (0..m)
            .map(|_| match r.below(5) {
                0 => Term::Return,
                1 => Term::Br(r.below(m) as u32),
                2 | 3 => Term::CondBr(r.below(m) as u32, r.below(m) as u32),
                _ => Term::Switch(
                    r.below(m) as u32,
                    (0..r.below(6))
                        .map(|k| (k as i64, r.below(m) as u32))
                        .collect(),
                ),
            })
            .collect();
        shapes.push(("random", v));
    }
    for (name, terms) in shapes {
        let t = std::time::Instant::now();
        // the structurizer recurses per nesting level: give it the translator's worker stack
        let res = std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || structurize(&terms).map(|_| ()))
            .unwrap()
            .join()
            .unwrap();
        let _ = res;
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "{name}: {:?}",
            t.elapsed()
        );
    }
}

/// Mutated root signatures (RTS0 of the Godot corpus) parse or fail cleanly, and translate.
#[test]
fn mutated_root_signatures_never_panic() {
    let _alone = alone();
    let mut r = Rng(0x5151_5151);
    for (_, bytes) in corpus() {
        let c = Container::parse(&bytes).unwrap();
        let Some(rts) = c.root_signature() else {
            continue;
        };
        for _ in 0..200 {
            let mut m = rts.to_vec();
            mutate(&mut r, &mut m);
            if let Ok(layout) = vmmate_dxil::rootsig::parse_rts0(&m) {
                let t = std::time::Instant::now();
                let _ = vmmate_dxil::translate(
                    &bytes,
                    &Options {
                        binding: msl::Binding::Root(layout),
                        ..Default::default()
                    },
                );
                check_time(t, &m);
            }
        }
    }
}

// ---- structure-aware generation (tests/bcgen): shapes DXC never emits, through `translate` ----

mod bcgen;
use bcgen::{GenTerm, Host, W, code};
use vmmate_dxil::ir::Type;

/// `translate` an input with a time limit; returns the result.
fn timed_translate(bytes: &[u8]) -> Result<msl::Translated, vmmate_dxil::Error> {
    let t = std::time::Instant::now();
    let r = vmmate_dxil::translate(bytes, &Options::default());
    check_time(t, bytes);
    r
}

/// A compute host shader for generated entry bodies.
fn cs_host() -> Host {
    Host::new(bcgen::corpus_file("feature/cs_features-control.cso"))
}

/// Finding 1 (2026-10-28): a switch with 65k distinct targets became an if-chain nested once
/// per target, which the emitter walked recursively: a stack overflow on the 64 MiB worker
/// (an abort under panic=abort). Now one flat `if / else if` chain.
#[test]
fn switch_with_65k_targets_translates() {
    let _alone = alone();
    let host = cs_host();
    let n = 65000u32;
    let merge = n + 1;
    let mut blocks = vec![GenTerm::Switch(
        merge,
        (0..n).map(|i| (i64::from(i), i + 1)).collect(),
    )];
    blocks.extend((0..n).map(|_| GenTerm::Br(merge)));
    blocks.push(GenTerm::Ret);
    let body = bcgen::cfg_body(&host, host.module_values(), &blocks);
    let bytes = host.build(&[], &body);
    let t = timed_translate(&bytes).expect("65k-way switch translates");
    assert!(t.source.matches("} else if (").count() >= (n - 1) as usize);
}

/// Structure-aware switch fan-outs: random block graphs of switches (fan-out 1..65k), branches
/// and returns, mostly forward (some back edges: loops, or irreducible graphs that must fail
/// cleanly). Each translates or fails within the time limit, under the allocation cap.
#[test]
fn generated_switch_fan_outs_finish_quickly() {
    let _alone = alone();
    let host = cs_host();
    let base = host.module_values();
    let mut r = Rng(0x5eed_5717_c4ed_0001);
    for iter in 0..120 {
        let n = match iter % 10 {
            0 => 2 + r.below(60000),
            1..=3 => 2 + r.below(4000),
            _ => 2 + r.below(200),
        } as u32;
        let mut blocks = Vec::with_capacity(n as usize);
        // past the structurizer's 2^18 cases per function some inputs fail cleanly; more
        // would only measure the generator
        let mut budget = 300_000usize;
        for b in 0..n {
            let fwd = |r: &mut Rng| {
                if b + 1 < n && r.below(8) != 0 {
                    b + 1 + r.below((n - b - 1) as usize) as u32
                } else {
                    r.below(n as usize) as u32
                }
            };
            let t = if b + 1 == n {
                GenTerm::Ret
            } else {
                match r.below(6) {
                    0 => GenTerm::Ret,
                    1 | 2 => GenTerm::Br(fwd(&mut r)),
                    _ => {
                        let fan = if r.below(20) == 0 {
                            r.below(n as usize)
                        } else {
                            1 + r.below(16)
                        }
                        .min(budget);
                        budget -= fan;
                        let d = fwd(&mut r);
                        GenTerm::Switch(d, (0..fan).map(|k| (k as i64, fwd(&mut r))).collect())
                    }
                }
            };
            blocks.push(t);
        }
        let body = bcgen::cfg_body(&host, base, &blocks);
        let _ = timed_translate(&host.build(&[], &body));
    }
}

/// Constant GEPs over the host's groupshared global: a DAG `levels` deep where each GEP
/// lists the previous one `fan` times (`ill_typed`: as indices too). The entry loads
/// through the last one.
fn gep_dag(host: &Host, levels: u32, fan: u32, ill_typed: bool) -> Vec<u8> {
    let i32t = u64::from(host.ty(&Type::Int(32)));
    let (g, gptr) = host.global(3);
    let gptr = u64::from(gptr);
    let m0 = u64::from(host.module_values());
    // extra module constants: c0 = i32 0 (id m0), then the GEPs (ids m0+1 ..)
    let consts = {
        let mut w = W::default();
        w.block(host.module_width, 11, 4, |c| {
            c.record(4, code::SETTYPE, &[i32t]);
            c.record(4, code::INTEGER, &[0]);
            c.record(4, code::SETTYPE, &[gptr]);
            c.record(
                4,
                code::CE_INBOUNDS_GEP,
                &[gptr, u64::from(g), i32t, m0, i32t, m0],
            );
            for j in 1..u64::from(levels) {
                let prev = m0 + j;
                let mut ops = vec![gptr, prev];
                for _ in 1..fan {
                    if ill_typed {
                        ops.extend([gptr, prev]);
                    } else {
                        ops.extend([i32t, m0]);
                    }
                }
                c.record(4, code::CE_INBOUNDS_GEP, &ops);
            }
        });
        w.out
    };
    let last = m0 + u64::from(levels);
    let base = m0 + u64::from(levels) + 1;
    let wd = host.fn_width;
    let body = W::body(wd, |b| {
        b.record(wd, code::DECLAREBLOCKS, &[1]);
        // load i32, align 4: [ptr (relative), ty, align, volatile]
        b.record(wd, code::LOAD, &[base - last, i32t, 3, 0]);
        b.record(wd, code::RET, &[]);
    });
    host.build(&consts, &body)
}

fn shared_host() -> Host {
    Host::new(bcgen::corpus_file("feature/cs_features-shared_reduce.cso"))
}

/// Finding 2 (2026-10-28): a constant GEP listing the previous GEP k times, 17 levels deep,
/// made the global-use walk take k^17 steps. Such GEPs are now rejected when parsed (operands
/// type-checked), and the walk visits each constant once.
#[test]
fn constant_gep_dag_finishes_quickly() {
    let _alone = alone();
    let host = shared_host();
    let r = timed_translate(&gep_dag(&host, 24, 16, true));
    assert!(r.is_err(), "ill-typed constant GEP operands are refused");
    // a well-typed chain as deep: fine or a clean error, and quick
    let _ = timed_translate(&gep_dag(&host, 24, 16, false));
}

/// Structure-aware GEP DAGs: random depths, fan-outs and operand types.
#[test]
fn generated_gep_dags_finish_quickly() {
    let _alone = alone();
    let host = shared_host();
    let mut r = Rng(0x0ce9_da95_0002);
    for _ in 0..60 {
        let levels = 1 + r.below(64) as u32;
        let fan = 1 + r.below(32) as u32;
        let _ = timed_translate(&gep_dag(&host, levels, fan, r.below(2) == 0));
    }
}

/// Finding 3 (2026-10-28): the output budget was per labeled block (each block swapped the
/// buffer) and a full buffer silently dropped lines, so a translation could return truncated
/// MSL as Ok. Now one budget covers all text: under any budget the result is the complete
/// translation or an error.
#[test]
fn output_budget_never_truncates() {
    let _alone = alone();
    for (name, bytes) in corpus().into_iter().step_by(7) {
        let opts = if name.contains("godot47") || name.contains("sm66") || name.contains("/mesh/") {
            continue;
        } else {
            Options::default()
        };
        let Ok(full) = vmmate_dxil::translate(&bytes, &opts) else {
            continue;
        };
        let n = full.source.len();
        let limits = (0..32)
            .map(|k| n * k / 32)
            .chain([n.saturating_sub(1), n, n + 1]);
        for limit in limits {
            match msl::translate_with_output_limit(&bytes, &opts, limit) {
                Ok(t) => {
                    assert!(
                        t.source.len() <= limit,
                        "{name}: {} > limit {limit}",
                        t.source.len()
                    );
                    assert_eq!(t.source, full.source, "{name}: limit {limit} of {n}");
                }
                Err(e) => {
                    assert!(limit < n, "{name}: limit {limit} >= {n} fails: {e}");
                    assert!(e.to_string().contains("output budget"), "{name}: {e}");
                }
            }
        }
    }
}

/// Finding 3 at scale: a body with 65k labeled blocks nested in a ladder costs one copy of
/// its text, and a budget smaller than the text is an error.
#[test]
fn nested_blocks_under_a_small_budget_fail_cleanly() {
    let _alone = alone();
    let host = cs_host();
    // a ladder of diamonds through switches: 0 -> {1,2} -> 3 -> {4,5} -> 6 ...
    let k = 20000u32;
    let mut blocks = Vec::new();
    for i in 0..k {
        let b = 3 * i;
        blocks.push(GenTerm::Switch(b + 2, vec![(0, b + 1)]));
        blocks.push(GenTerm::Br(b + 3));
        blocks.push(GenTerm::Br(b + 3));
    }
    blocks.push(GenTerm::Ret);
    let bytes = host.build(&[], &bcgen::cfg_body(&host, host.module_values(), &blocks));
    let full = timed_translate(&bytes);
    if let Ok(full) = &full {
        let n = full.source.len();
        let t = std::time::Instant::now();
        let r = msl::translate_with_output_limit(&bytes, &Options::default(), n / 2);
        check_time(t, &bytes);
        assert!(
            r.is_err(),
            "half the budget must fail, not truncate or overrun"
        );
    }
}
