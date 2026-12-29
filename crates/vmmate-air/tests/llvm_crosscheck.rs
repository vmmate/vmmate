//! The writer against LLVM itself and against our own independent bitstream reader.
//!
//! With LLVM 15 present (VMMATE_AIR_LLVM15=<bin dir>, or llvm-dis-15 on PATH), every module is
//! checked three ways: llvm-dis reads our bitcode, llvm-as re-verifies the disassembly, and the
//! disassembly equals LLVM's own encoding of our textual IR after the same round trip. Without
//! it the LLVM half prints a SKIP line; the reader half always runs.

mod common;

use std::path::Path;
use std::process::Command;

use vmmate_air::air::{self, AirTarget};
use vmmate_air::bitcode::{self, BitcodeOptions};
use vmmate_air::ir::Module;
use vmmate_air::{golden, metallib, text};

fn modules() -> Vec<(String, Module)> {
    let mut v: Vec<(String, Module)> = Vec::new();
    for t in [AirTarget::metal31(), AirTarget::metal32()] {
        for k in [
            Some(golden::FILL),
            Some(golden::SAXPY),
            Some(golden::REDUCE),
            None,
        ] {
            v.push((
                format!("{}-{}", k.unwrap_or("all"), t.language_version.1),
                golden::module(&t, k),
            ));
        }
    }
    v.push(("kitchen".into(), common::kitchen_sink()));
    for s in 0..40 {
        v.push((format!("random{s}"), common::random_module(s)));
    }
    v
}

fn bare() -> BitcodeOptions {
    BitcodeOptions {
        darwin_wrapper: false,
        ..Default::default()
    }
}

#[test]
fn every_module_verifies() {
    for (name, m) in modules() {
        assert!(m.verify().is_ok(), "{name}: {:?}", m.errors);
    }
}

#[test]
fn our_reader_walks_every_module() {
    use vmmate_dxil::bitstream::{Entry, parse};
    for (name, m) in modules() {
        for opts in [bare(), BitcodeOptions::default()] {
            let bc = bitcode::write(&m, &opts).unwrap();
            let blocks = parse(&bc).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let ids: Vec<u32> = blocks.iter().map(|b| b.id).collect();
            assert_eq!(ids, [13, 8, 23], "{name}: identification, module, strtab");
            let module = &blocks[1];
            let nfuncs = m.functions.iter().filter(|f| f.body.is_some()).count();
            let fblocks = module.blocks().filter(|b| b.id == 12).count();
            assert_eq!(fblocks, nfuncs, "{name}: one function block per definition");
            // VSTOFFSET points at the module-level VST, whose FNENTRY offsets point at the
            // function blocks (both in 32-bit words from the magic)
            let vst_off = module.records().find(|r| r.code == 13).map(|r| r.ops[0]);
            let vst = module.blocks().find(|b| b.id == 14);
            if nfuncs > 0 {
                let (vst_off, vst) = (vst_off.unwrap(), vst.unwrap());
                // body_bits starts after the length word; the block starts two words earlier
                assert_eq!(
                    vst.body_bits.start as u64 / 32 - 2,
                    vst_off,
                    "{name}: VSTOFFSET"
                );
                let mut fstarts: Vec<u64> = module
                    .entries
                    .iter()
                    .filter_map(|e| match e {
                        Entry::Block(b) if b.id == 12 => Some(b.body_bits.start as u64 / 32 - 2),
                        _ => None,
                    })
                    .collect();
                let mut entries: Vec<u64> = vst.records().map(|r| r.ops[1]).collect();
                fstarts.sort();
                entries.sort();
                assert_eq!(fstarts, entries, "{name}: FNENTRY offsets");
            }
        }
    }
}

fn run(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(out.stdout)
}

fn dis(tool: &Path, bc: &Path) -> Result<String, String> {
    let out = run(Command::new(tool).arg(bc).arg("-o").arg("-"))?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter(|l| !l.starts_with("; ModuleID"))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-air-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn llvm15_reads_and_agrees() {
    let Some(llvm) = common::llvm15() else {
        println!(
            "SKIP llvm15: set VMMATE_AIR_LLVM15 to an LLVM 15 bin dir (llvm-as, llvm-dis, llvm-bcanalyzer)"
        );
        return;
    };
    let dir = scratch("llvm15");
    let mut checked = 0;
    for (name, m) in modules() {
        let ours = dir.join(format!("{name}.bc"));
        let ll = dir.join(format!("{name}.ll"));
        let theirs = dir.join(format!("{name}.ref.bc"));
        let redis = dir.join(format!("{name}.redis.ll"));
        std::fs::write(&ours, bitcode::write(&m, &bare()).unwrap()).unwrap();
        std::fs::write(&ll, text::print(&m)).unwrap();
        let a = dis(&llvm.dis, &ours)
            .unwrap_or_else(|e| panic!("{name}: llvm-dis rejects our bitcode: {e}"));
        run(Command::new(&llvm.as_).arg(&ll).arg("-o").arg(&theirs))
            .unwrap_or_else(|e| panic!("{name}: llvm-as rejects our text: {e}"));
        let b = dis(&llvm.dis, &theirs).unwrap();
        assert_eq!(
            a, b,
            "{name}: our bitcode and LLVM's encoding of our text disagree"
        );
        // llvm-as runs the IR verifier on what llvm-dis read back
        std::fs::write(&redis, &a).unwrap();
        run(Command::new(&llvm.as_)
            .arg(&redis)
            .arg("-o")
            .arg(dir.join(format!("{name}.v.bc"))))
        .unwrap_or_else(|e| panic!("{name}: our bitcode does not verify: {e}"));
        if llvm.bcanalyzer.exists() {
            let dump = run(Command::new(&llvm.bcanalyzer).arg("-dump").arg(&ours))
                .unwrap_or_else(|e| panic!("{name}: llvm-bcanalyzer: {e}"));
            let dump = String::from_utf8_lossy(&dump);
            // bcanalyzer 15 has no name for block 26 (sync scope names), which LLVM 15 writes too
            let unknown = dump
                .lines()
                .any(|l| l.contains("<UnknownBlock") && !l.contains("<UnknownBlock26 "));
            assert!(!unknown, "{name}: a block LLVM does not know");
        }
        checked += 1;
    }
    // the bitcode inside each golden metallib (Darwin-wrapped) reads the same
    for k in [golden::FILL, golden::SAXPY, golden::REDUCE] {
        let t = AirTarget::default();
        let m = golden::module(&t, Some(k));
        let lib = air::metallib(&[&m], &t, &BitcodeOptions::default()).unwrap();
        let p = metallib::parse(&lib).unwrap();
        let wrapped = dir.join(format!("{k}.wrapped.bc"));
        std::fs::write(&wrapped, &lib[p.functions[0].bitcode.clone()]).unwrap();
        let bare_path = dir.join(format!("{k}.bare.bc"));
        std::fs::write(&bare_path, bitcode::write(&m, &bare()).unwrap()).unwrap();
        assert_eq!(
            dis(&llvm.dis, &wrapped).unwrap(),
            dis(&llvm.dis, &bare_path).unwrap(),
            "{k}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    println!("llvm15: {checked} modules agree with LLVM 15");
}

#[test]
fn newer_llvm_reads_typed_bitcode() {
    let Some(tool) = common::llvm_dis_new() else {
        println!("SKIP newer llvm-dis: none found (VMMATE_AIR_LLVM_DIS_NEW)");
        return;
    };
    let dir = scratch("llvmnew");
    for (name, m) in modules() {
        let ours = dir.join(format!("{name}.bc"));
        std::fs::write(&ours, bitcode::write(&m, &bare()).unwrap()).unwrap();
        dis(&tool, &ours).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
