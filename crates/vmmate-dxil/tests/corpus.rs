//! The in-repo DXIL corpus (tests/corpus): every shader parses and translates. Metal
//! compilation of the same corpus runs on the GPU host (crates/vmmate-metal/tests/
//! dxil_corpus.rs, under the gpu-tests lock).

use std::path::PathBuf;

use vmmate_dxil::msl::Binding;
use vmmate_dxil::{Options, translate};

/// The shader's embedded root signature, else one table per resource class.
pub fn root_options(bytes: &[u8]) -> Options {
    let c = vmmate_dxil::container::Container::parse(bytes).unwrap();
    let layout = match c.root_signature() {
        Some(r) => vmmate_dxil::rootsig::parse_rts0(r).unwrap(),
        None => vmmate_dxil::rootsig::synthesize(&vmmate_dxil::parse(bytes).unwrap().info),
    };
    Options {
        binding: Binding::Root(layout),
        ..Default::default()
    }
}

pub fn corpus() -> Vec<(String, Vec<u8>)> {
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
    out
}

#[test]
fn corpus_translates() {
    let mut failures = Vec::new();
    let all = corpus();
    assert!(!all.is_empty());
    for (name, bytes) in &all {
        // SM 6.6 descriptor-heap shaders and Godot (registers past D3D11 slots) need the root model
        if !name.contains("sm66")
            && !name.contains("godot47")
            && !name.contains("/mesh/")
            && let Err(e) = translate(bytes, &Options::default())
        {
            failures.push(format!("{name}: {e}"));
        }
        // raw / structured SRVs as buffers (vmmate-gpu's slot models)
        let sb = Options {
            srv_buffers: true,
            ..Default::default()
        };
        if !name.contains("sm66")
            && !name.contains("godot47")
            && !name.contains("/mesh/")
            && let Err(e) = translate(bytes, &sb)
        {
            failures.push(format!("{name} (SRV buffers): {e}"));
        }
        if let Err(e) = translate(bytes, &root_options(bytes)) {
            failures.push(format!("{name} (root binding): {e}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A constant buffer's declared size comes from the app's DXIL: a shader declaring 1 MiB
/// with a constant read at a row past 64 KiB must not read past what the executor binds
/// (64 KiB at most): the binding asks for at most 64 KiB and such a row reads 0.
#[test]
fn oversized_declared_cbuffers_never_read_past_64_kib() {
    let mut checked = 0;
    for (name, bytes) in corpus() {
        let Ok(mut sh) = vmmate_dxil::parse(&bytes) else {
            continue;
        };
        if sh.info.resources.cbvs.is_empty() {
            continue;
        }
        for cb in &mut sh.info.resources.cbvs {
            cb.cb_size = 1 << 20;
        }
        // every constant row of a cbufferLoadLegacy moves past row 4096 (inside 1 MiB)
        use vmmate_dxil::ir::{Const, Op, ValueKind};
        let m = &mut sh.module;
        let base = m.values.len();
        let legacy: Vec<usize> = m
            .values
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                matches!(v.kind, ValueKind::Function(f)
                    if m.functions[f].name.starts_with("dx.op.cbufferLoadLegacy"))
            })
            .map(|(i, _)| i)
            .collect();
        let mut rows = Vec::new();
        for f in &m.functions {
            for b in f.body.iter().flat_map(|b| b.blocks.iter()) {
                for i in &b.insts {
                    if let Op::Call { callee, args } = &i.op
                        && legacy.contains(&(*callee as usize))
                        && let Some(r) = args.get(2)
                    {
                        rows.push(*r as usize);
                    }
                }
            }
        }
        let mut moved = false;
        for r in rows {
            let v = if r < base {
                m.values.get_mut(r)
            } else {
                m.functions
                    .iter_mut()
                    .filter_map(|f| f.body.as_mut())
                    .find_map(|b| b.values.get_mut(r - base))
            };
            if let Some(v) = v
                && let ValueKind::Const(Const::Int(ref mut x)) = v.kind
            {
                *x = 60_000;
                moved = true;
            }
        }
        if !moved {
            continue;
        }
        let Ok(t) = vmmate_dxil::msl::translate_shader(&sh, &Options::default()) else {
            continue;
        };
        for b in &t.constant_buffers {
            assert!(
                b.bytes <= 65536,
                "{name}: cb{} binds {} bytes",
                b.register,
                b.bytes
            );
        }
        // the constant buffers' names, then every constant index into one
        let names: Vec<String> = t
            .source
            .lines()
            .filter(|l| l.contains("constant uint4 *"))
            .filter_map(|l| l.split("constant uint4 *").nth(1))
            .filter_map(|r| r.split_whitespace().next().map(str::to_string))
            .collect();
        for n in &names {
            for (at, _) in t.source.match_indices(&format!("{n}[")) {
                let rest = &t.source[at + n.len() + 1..];
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                if let Ok(row) = digits.parse::<u64>() {
                    assert!(row < 4096, "{name}: unchecked read of {n} row {row}");
                }
            }
            checked += 1;
        }
    }
    assert!(checked > 0, "no corpus shader reads a constant buffer");
}

/// Godot's SSAO kernel (Mesa-built DXIL) fills its 128-float sample table with stores at
/// constant indices and reads it at a dynamic one: the table becomes a program-scope
/// `constant` array (no per-thread stores), a local array written with computed values stays
/// a thread array.
#[test]
fn constant_tables_become_program_scope_constants() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus/godot47");
    let bytes = std::fs::read(dir.join("SsaoShaderRD-2ccb508cb2e18a06.cso")).unwrap();
    let src = translate(&bytes, &root_options(&bytes)).unwrap().source;
    let tables: Vec<&str> = src
        .lines()
        .filter(|l| l.starts_with("constant float a") && l.contains("[128] = {"))
        .collect();
    assert!(!tables.is_empty(), "no constant table\n{src}");
    for l in tables {
        let name = l["constant float ".len()..].split('[').next().unwrap();
        assert!(
            !src.lines()
                .any(|x| x.trim_start().starts_with(&format!("{name}["))),
            "{name} is still stored to"
        );
        assert!(src.contains(&format!("= {name}[")), "{name} is never read");
    }
}

/// Every loop of every corpus shader spends the loop budget at its head
/// (`vmmate_dxbc::msl::loop_budget`), and the entry declares the counter once. The root model
/// never reports a spent budget (the executor binds no sizes table there). Loops that
/// hold a group barrier spend the group-uniform counter instead, declared once beside the other
/// (Godot's SDFGI preprocess kernel has one).
#[test]
fn corpus_loops_spend_the_loop_budget() {
    use vmmate_dxbc::msl::{
        loop_budget, loop_budget_decl, loop_budget_group_decl, loop_budget_group_head,
        loop_budget_head,
    };
    let (Some(head), Some(ghead)) = (
        loop_budget_head(loop_budget(), false),
        loop_budget_group_head(loop_budget(), false),
    ) else {
        return;
    };
    let decl = loop_budget_decl(loop_budget(), None);
    let gdecl = loop_budget_group_decl(loop_budget());
    let (mut looped, mut grouped) = (0, 0);
    for (name, bytes) in corpus() {
        let Ok(t) = translate(&bytes, &root_options(&bytes)) else {
            continue;
        };
        assert!(!t.loop_hits && !t.source.contains("vmm_lh"), "{name}");
        let lines: Vec<&str> = t.source.lines().collect();
        let loops = lines
            .iter()
            .filter(|l| l.trim() == "while (true) {")
            .count();
        let heads = lines
            .windows(2)
            .filter(|w| w[0].trim() == "while (true) {" && w[1].trim() == head)
            .count();
        let gheads = lines
            .windows(2)
            .filter(|w| w[0].trim() == "while (true) {" && w[1].trim() == ghead)
            .count();
        assert_eq!(
            heads + gheads,
            loops,
            "{name}: a loop without the budget head"
        );
        let decls = lines.iter().filter(|l| l.trim() == decl).count();
        assert_eq!(decls, usize::from(loops > 0), "{name}: budget declarations");
        let gdecls = lines.iter().filter(|l| l.trim() == gdecl).count();
        assert_eq!(
            gdecls,
            usize::from(gheads > 0),
            "{name}: group declarations"
        );
        looped += usize::from(loops > 0);
        grouped += usize::from(gheads > 0);
    }
    assert!(looped > 0, "no corpus shader has a loop");
    assert!(
        grouped > 0,
        "no corpus shader has a loop holding a group barrier"
    );
}

/// In the slot model (vmmate-gpu's), a compute kernel with loops reports a spent budget:
/// it declares the hit word's type once, takes the UAV sizes table once (whether or not its raw UAVs
/// or SRV buffers ask for it too) and every loop head adds to the hit word in its exhausted branch.
/// Other stages' loops and kernels without loops report nothing.
#[test]
fn slot_model_compute_loops_report_a_spent_budget() {
    use vmmate_dxbc::msl::{
        LOOP_HITS_TYPE, UAV_SIZES_SLOT, loop_budget, loop_budget_decl, loop_budget_group_head,
        loop_budget_head,
    };
    use vmmate_dxil::container::ShaderKind;
    let (Some(report), Some(plain)) = (
        loop_budget_head(loop_budget(), true),
        loop_budget_head(loop_budget(), false),
    ) else {
        return;
    };
    let table = format!("constant uint *vmm_uav_sizes [[buffer({UAV_SIZES_SLOT})]]");
    let (mut reporting, mut flat) = (0, 0);
    for (name, bytes) in corpus() {
        let Ok(t) = translate(&bytes, &Options::default()) else {
            continue;
        };
        let src = &t.source;
        let lines: Vec<&str> = src.lines().collect();
        let loops = lines
            .iter()
            .filter(|l| l.trim() == "while (true) {")
            .count();
        let compute = t.stage == ShaderKind::Compute;
        let head = if compute { report } else { plain };
        // loops holding a group barrier spend the group-uniform counter
        let ghead = loop_budget_group_head(loop_budget(), compute).unwrap_or_default();
        let heads = lines
            .windows(2)
            .filter(|w| {
                w[0].trim() == "while (true) {" && (w[1].trim() == head || w[1].trim() == ghead)
            })
            .count();
        assert_eq!(heads, loops, "{name}: a loop without its budget head");
        if compute && loops > 0 {
            assert!(t.loop_hits, "{name}");
            assert_eq!(src.matches(LOOP_HITS_TYPE).count(), 1, "{name}");
            assert_eq!(src.matches(table.as_str()).count(), 1, "{name}");
            let decl = loop_budget_decl(loop_budget(), Some("vmm_uav_sizes"));
            assert_eq!(src.matches(decl.as_str()).count(), 1, "{name}");
            reporting += 1;
        } else {
            assert!(!t.loop_hits, "{name}");
            for absent in ["VmmLoopHits", "vmm_lh", "vmm_spin_hit"] {
                assert!(!src.contains(absent), "{name}: {absent}");
            }
            flat += usize::from(compute);
        }
    }
    assert!(reporting > 0, "no corpus compute shader has a loop");
    assert!(flat > 0, "no corpus compute shader without a loop");
}
