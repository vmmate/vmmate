//! OPT-X64 S1 VRA: word-for-word identical translation check with `Config::vra == false`.
//!
//! Translates every instruction form in `tests/mutation.rs`'s `FORMS` table under three
//! configurations (`default`, the engine's shipping default set `engine`, and the same with
//! `nzcv_carrier` forced on `engine_carrier`), normalizes per-process `HInst` heap pointer
//! immediates before unplaced `BL` helper stubs, hashes the emitted AArch64 words, and compares
//! them against the committed golden file generated from the pre-S1 base (`50af5dbfda`).
//! `tests/golden/vra_off.txt` is the debug-profile table; release builds omit the debug-only x87
//! entry counters under `cfg!(debug_assertions)` (`X87RangeEntries`, `X87NeonZoneEntries`,
//! `X87Pc64Entries`, `X87NeonSideExits`).
//!
//! To regenerate (only when intentionally updating the baseline):
//! `VMMATE_X86_UPDATE_VRA_GOLDEN=1 cargo test -p vmmate-x86 --test vra_golden`

#[path = "difforacle/allon.rs"]
mod allon;
#[path = "common/mutation_forms.rs"]
mod mutation_forms;

use mutation_forms::FORMS;
use std::fmt::Write as _;
use std::path::Path;
use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit;

const GOLDEN: &str = include_str!("golden/vra_off.txt");

/// The three configurations tested with `vra = false`:
/// 1. `Config::default()`
/// 2. The engine's x64 default set (`allon::config()` with x64's `nzcv_carrier = false`)
/// 3. The same engine default set with `nzcv_carrier = true` forced.
fn configs() -> [(&'static str, Config); 3] {
    let mut engine = allon::config();
    engine.nzcv_carrier = false;
    engine.vra = false;
    let mut engine_carrier = allon::config();
    engine_carrier.nzcv_carrier = true;
    engine_carrier.vra = false;
    [
        ("default", Config::default()),
        ("engine", engine),
        ("engine_carrier", engine_carrier),
    ]
}

/// Assemble every form in `FORMS` in one `clang` invocation and return each form's raw bytes.
fn assemble_all() -> Vec<Vec<u8>> {
    let mut asm = String::new();
    for (i, &(src, _, _, _)) in FORMS.iter().enumerate() {
        let _ = writeln!(asm, "_f{i}:\n{src}");
    }
    asm.push_str("_fend:\nnop\n");
    let obj = testkit::assemble(&asm).expect("assemble mutation FORMS");
    (0..FORMS.len())
        .map(|i| obj.func(&format!("f{i}")).to_vec())
        .collect()
}

/// Zero the 64-bit immediate of `MOVZ rd, #..; MOVK rd, #.., lsl 16; MOVK rd, #.., lsl 32;
/// MOVK rd, #.., lsl 48` when immediately followed by `0x0000_0000` (an unplaced `bl_to` helper
/// stub relocation). Those 4 words hold a process-specific `Box<HInst>` heap pointer emitted by
/// `Tr::helper_inst_body`; opcodes, shift amounts, and destination register stay intact.
fn normalize_hinst(words: &mut [u32]) {
    let mut i = 0;
    while i + 4 < words.len() {
        let rd = words[i] & 0x1f;
        let is_hinst_imm = (words[i] & 0xffe0_0000) == 0xd280_0000
            && (words[i + 1] & 0xffe0_001f) == (0xf2a0_0000 | rd)
            && (words[i + 2] & 0xffe0_001f) == (0xf2c0_0000 | rd)
            && (words[i + 3] & 0xffe0_001f) == (0xf2e0_0000 | rd)
            && words[i + 4] == 0;
        if is_hinst_imm {
            for w in &mut words[i..i + 4] {
                *w &= !(0xffff << 5);
            }
            i += 5;
        } else {
            i += 1;
        }
    }
}

fn fnv1a_64(words: &[u32]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &w in words {
        for b in w.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

fn generate_table() -> String {
    let _g = testkit::lock();
    let w = testkit::window();
    assert_eq!(
        w.code,
        testkit::WINDOW_BASE,
        "guest window must sit at WINDOW_BASE for deterministic RIPs"
    );
    let assembled = assemble_all();
    let cfgs = configs();
    let mut out = String::new();
    for (cfg_name, cfg) in cfgs {
        for (i, &(src, _, _, _)) in FORMS.iter().enumerate() {
            let code = &assembled[i];
            // SAFETY: the test window is mapped RW for the process lifetime and we hold
            // `testkit::lock()`.
            let region =
                unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
            region.fill(0xcc);
            region[..code.len()].copy_from_slice(code);
            let mut words = jit::block_words(cfg, w.code)
                .unwrap_or_else(|| panic!("{cfg_name} [{i}] {src}: block_words returned None"));
            normalize_hinst(&mut words);
            let hash = fnv1a_64(&words);
            let clean_src = src.replace('\n', "\\n");
            let _ = writeln!(
                out,
                "{cfg_name}\t{i}\t{}\t{hash:016x}\t{clean_src}",
                words.len()
            );
        }
    }
    out
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "tests/golden/vra_off.txt is the debug-profile table; release omits cfg!(debug_assertions) x87 entry counters (X87RangeEntries, X87NeonZoneEntries, X87Pc64Entries, X87NeonSideExits)"
)]
fn vra_off_words_match_golden() {
    // VMMATE_X86_LEVERS_FORCE rewrites every Config the translator sees, so the hashes taken
    // without it cannot match; the table's third config already covers the forced carrier.
    if std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_some_and(|v| !v.is_empty()) {
        eprintln!("vra_golden: skipped under VMMATE_X86_LEVERS_FORCE");
        return;
    }
    let actual = generate_table();
    if std::env::var_os("VMMATE_X86_UPDATE_VRA_GOLDEN").as_deref() == Some("1".as_ref()) {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/vra_off.txt");
        std::fs::write(&p, &actual).expect("write golden/vra_off.txt");
        return;
    }
    if actual == GOLDEN {
        return;
    }
    let want: Vec<&str> = GOLDEN.lines().collect();
    let got: Vec<&str> = actual.lines().collect();
    let mut diffs = Vec::new();
    for k in 0..want.len().max(got.len()) {
        let w = want.get(k).copied().unwrap_or("<missing>");
        let g = got.get(k).copied().unwrap_or("<missing>");
        if w != g {
            diffs.push(format!("line {}:\n  want: {w}\n  got:  {g}", k + 1));
            if diffs.len() >= 20 {
                break;
            }
        }
    }
    panic!(
        "vra=false word-hash mismatch ({} want lines, {} got lines; showing first {} diffs):\n{}",
        want.len(),
        got.len(),
        diffs.len(),
        diffs.join("\n")
    );
}
