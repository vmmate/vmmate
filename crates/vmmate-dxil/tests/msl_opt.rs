//! Block CG1's `MslOpt::CB` on DXIL (docs/designs/msl-codegen.md): constant buffers of a
//! declared size become references to sized structs, and nothing else in the MSL changes.

use std::path::PathBuf;

use vmmate_dxil::Options;
use vmmate_dxil::meta::{ResClass, ResKind};
use vmmate_dxil::msl::{Binding, MslOpt, SlotRange};

fn corpus() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus")];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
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

/// Each class's declared ranges at consecutive slots (typed UAVs from 16), as the D3D12
/// replay's slot maps place them.
fn sequential_map(bytes: &[u8]) -> Option<Vec<SlotRange>> {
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
            map.push(SlotRange {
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

/// The MSL with MslOpt::CB undone: struct blocks dropped, references back to pointers.
fn undo_cb(src: &str) -> String {
    let mut out = Vec::new();
    let mut names = Vec::new();
    let mut lines = src.lines().peekable();
    while let Some(l) = lines.next() {
        if let Some(rest) = l.strip_prefix("struct VmmCb_") {
            names.push(rest.trim_end_matches(" {").to_string());
            for l in lines.by_ref() {
                if l == "};" {
                    break;
                }
            }
            if lines.peek() == Some(&"") {
                lines.next();
            }
            continue;
        }
        out.push(l);
    }
    let mut s = out.join("\n") + "\n";
    for n in names {
        s = s
            .replace(
                &format!("constant VmmCb_{n} &{n} "),
                &format!("constant uint4 *{n} "),
            )
            .replace(&format!("{n}.v["), &format!("{n}["));
    }
    s
}

/// Store temporaries are named by the output length at their point (`vmm_sa<len>`), which
/// the longer `.v[` reads shift: name them by order instead.
fn output_named(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(i) = rest.find("vmm_sa") {
        out.push_str(&rest[..i + 6]);
        rest = rest[i + 6..].trim_start_matches(|c: char| c.is_ascii_digit());
        out.push('#');
    }
    out.push_str(rest);
    out
}

#[test]
fn constant_buffers_become_struct_references_and_nothing_else_changes() {
    let mut refs = 0;
    let mut translated = 0;
    for (name, bytes) in corpus() {
        let base = Options {
            srv_buffers: true,
            ..Default::default()
        };
        let base = if vmmate_dxil::translate(&bytes, &base).is_ok() {
            base
        } else {
            let Some(map) = sequential_map(&bytes) else {
                continue;
            };
            Options {
                binding: Binding::SlotMap(map),
                ..base
            }
        };
        let Ok(off) = vmmate_dxil::translate(&bytes, &base) else {
            continue;
        };
        let on = vmmate_dxil::translate(
            &bytes,
            &Options {
                msl: MslOpt(MslOpt::CB),
                ..base.clone()
            },
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        translated += 1;
        assert_eq!(on.constant_buffers, off.constant_buffers, "{name}");
        assert_eq!(on.resources, off.resources, "{name}");
        assert_eq!(
            output_named(&undo_cb(&on.source)),
            output_named(&off.source),
            "{name}"
        );
        for b in &on.constant_buffers {
            let at = format!(" [[buffer({})]]", b.slot);
            let is_ref = on.source.match_indices(&at).any(|(i, _)| {
                let head = &on.source[..i];
                let start = head.rfind([',', '(']).map_or(0, |k| k + 1);
                head[start..].trim_start().starts_with("constant VmmCb_")
            });
            refs += usize::from(is_ref);
            // only a dynamically indexed buffer (bound at 64 KiB) stays a pointer
            if !is_ref {
                assert_eq!(b.bytes, 65536, "{name}: cb{} stayed a pointer", b.register);
            }
        }
        // the struct holds exactly the bytes the executor binds
        for b in on.constant_buffers.iter().filter(|b| b.bytes != 65536) {
            assert!(
                on.source
                    .contains(&format!("    uint4 v[{}];", b.bytes / 16)),
                "{name}: cb{} rows",
                b.register
            );
        }
    }
    assert!(translated >= 100, "corpus translated: {translated}");
    assert!(refs >= 50, "constant buffers as references: {refs}");
}

/// MslOpt::SPECLOAD on DXIL: bound slot-model reads become a clamped read and a select (no
/// branch); the resources do not change; heap records (null descriptors) and root
/// descriptors (no size) keep the branch, so no read reaches address 0 or past 4 GiB.
#[test]
fn specload_selects_slot_reads_and_keeps_heap_branches() {
    let spec = MslOpt(MslOpt::SPECLOAD);
    let (mut changed, mut root) = (0, 0);
    for (name, bytes) in corpus() {
        let base = Options {
            srv_buffers: true,
            ..Default::default()
        };
        if let Ok(off) = vmmate_dxil::translate(&bytes, &base) {
            let on = vmmate_dxil::translate(
                &bytes,
                &Options {
                    msl: spec,
                    ..base.clone()
                },
            )
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(on.resources, off.resources, "{name}");
            assert_eq!(on.constant_buffers, off.constant_buffers, "{name}");
            if on.source != off.source {
                changed += 1;
                assert!(on.source.contains("select("), "{name}\n{}", on.source);
            }
        }
        let Ok(c) = vmmate_dxil::container::Container::parse(&bytes) else {
            continue;
        };
        let Some(layout) = c
            .root_signature()
            .and_then(|r| vmmate_dxil::rootsig::parse_rts0(r).ok())
        else {
            continue;
        };
        let Ok(t) = vmmate_dxil::translate(
            &bytes,
            &Options {
                binding: Binding::Root(layout),
                msl: spec,
                ..Default::default()
            },
        ) else {
            continue;
        };
        root += 1;
        // only root constants (scalar words clamped to their count) take the select form
        for l in t.source.lines().filter(|l| l.contains("select(")) {
            assert!(
                !l.contains("VmmRec")
                    && !l.contains("0xFFFFFFFFu")
                    && !l.contains("select(uint4(0)")
                    && !l.contains("][(uint(")
                    && !l.contains(".read("),
                "{name}: a heap or root-descriptor read lost its branch: {l}"
            );
        }
    }
    assert!(changed >= 10, "slot-model shaders changed: {changed}");
    assert!(root >= 5, "root-model shaders translated: {root}");
}

/// MslOpt::HWLD on DXIL: slot-model SRV texture loads read unguarded (no clamp_to_zero alpha
/// default left) and the resources do not change.
#[test]
fn hwld_reads_slot_srvs_unguarded() {
    let mut changed = 0;
    for (name, bytes) in corpus() {
        let base = Options {
            srv_buffers: true,
            msl: MslOpt(MslOpt::SPECLOAD),
            ..Default::default()
        };
        let Ok(off) = vmmate_dxil::translate(&bytes, &base) else {
            continue;
        };
        let on = vmmate_dxil::translate(
            &bytes,
            &Options {
                msl: MslOpt(MslOpt::SPECLOAD | MslOpt::HWLD),
                ..base.clone()
            },
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(on.resources, off.resources, "{name}");
        if on.source != off.source {
            changed += 1;
            assert!(!on.source.contains("vmm_clamp0"), "{name}\n{}", on.source);
        }
    }
    assert!(changed >= 1, "slot-model shaders changed: {changed}");
}
