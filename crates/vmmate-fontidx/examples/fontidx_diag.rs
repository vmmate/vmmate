//! Diagnostics over the font index (vmmate-fontidx), for the acceptance runs of
//! docs/specs/font-metrics-helper.md section 9. Reads files only; writes only an output index.
//!
//!   fontidx_diag why <index> [--all]
//!       Every kind-0 record whose file is an sfnt or a collection: the path, per refused face
//!       every rule that refuses it (FONT-3, FONT-6 items 1 to 5, FONT-11, MAX_TABLE), and per file
//!       one verdict line: "item 5 alone", "other face rules", "MAX_FILE_BLOBS", or "FONT-6 accepts
//!       all faces" (then kind 0 came from the helper's answer, IDX-5's view check or FONT-1).
//!       --all also lists the kind-0 files that are not sfnt files.
//!   fontidx_diag kinds <index>
//!       One line per record: section, kind, face count, name.
//!   fontidx_diag select-s <index-B> <index-A>
//!       The names for build S of FONT-INV-5 item 3: host and data files that are kind 0 in B
//!       only because FONT-6 item 5 refuses faces, and kind 1 in A. One per line.
//!   fontidx_diag make-s <index-B> <index-A> <out-S>
//!       select-s, then splice of those names (the list goes to standard error).
//!   fontidx_diag splice <unit-index> <other-index> <names-file> <out-index>
//!       The unit's index with the record of each name in <names-file> (one per line, as the index
//!       lists it) taken from <other-index> byte for byte, except each face's metrics index,
//!       renumbered to the copied 80-byte metrics record in the new file (section 4.2).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use vmmate_fontidx::index::{self, Layout, Placed, SpliceError};
use vmmate_fontidx::sfnt::{self, FileWhy};
use vmmate_fontidx::source::FontFile;

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

fn layout_of(path: &str, b: &[u8]) -> Result<Layout, String> {
    index::layout(b).ok_or_else(|| format!("{path}: fails the VMMFIDX1 reader check (section 4.2)"))
}

fn show(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

fn file_of(l: &Layout, r: &Placed) -> PathBuf {
    let name = OsStr::from_bytes(&r.name);
    if r.host {
        PathBuf::from(name)
    } else {
        Path::new(OsStr::from_bytes(&l.data_dir)).join(name)
    }
}

/// The face rules' view of a kind-0 record's file; `Err`: not opened (FONT-1).
fn why_of(file: &Path) -> Result<FileWhy, String> {
    FontFile::open(file, true)
        .map(|src| sfnt::why(&src))
        .map_err(|e| format!("{e:?}"))
}

fn why(path: &str, all: bool) -> Result<(), String> {
    let b = read(path)?;
    let l = layout_of(path, &b)?;
    let (mut item5, mut other_rules, mut accepted, mut not_sfnt, mut unopened) = (0, 0, 0, 0, 0);
    for r in l.records.iter().filter(|r| r.kind == 0) {
        let file = file_of(&l, r);
        let shown = file.display();
        let w = match why_of(&file) {
            Ok(w) => w,
            Err(e) => {
                unopened += 1;
                println!(
                    "{shown}: FONT-1: not opened ({e}: not a regular file of 1 byte to 256 MiB, or gone)"
                );
                continue;
            }
        };
        match &w {
            FileWhy::NotSfnt => {
                not_sfnt += 1;
                if all {
                    println!("{shown}: FONT-3: neither an sfnt nor a collection");
                }
            }
            FileWhy::Collection => {
                other_rules += 1;
                println!(
                    "{shown}: FONT-4: collection font count 0 or above 256, or its directory unreadable"
                );
                println!("{shown}: verdict: other face rules");
            }
            FileWhy::Faces { faces, blobs_over } => {
                let n = faces.len();
                for (i, (o, rs)) in faces
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, rs))| !rs.is_empty())
                {
                    let list: Vec<String> = rs.iter().map(ToString::to_string).collect();
                    println!(
                        "{shown}: face {i} of {n} (directory at {o}): {}",
                        list.join("; ")
                    );
                }
                let refused = faces.iter().any(|(_, rs)| !rs.is_empty());
                let verdict = if w.item5_alone() {
                    item5 += 1;
                    "item 5 alone".to_string()
                } else if refused {
                    other_rules += 1;
                    "other face rules".to_string()
                } else if *blobs_over {
                    other_rules += 1;
                    format!("MAX_FILE_BLOBS (FONT-INV-3): the {n} faces' blobs exceed 32 MiB")
                } else {
                    accepted += 1;
                    format!(
                        "FONT-6 accepts all {n} faces: kind 0 from the helper (IDX-2 status 0), IDX-5's view check, or FONT-1's path rule"
                    )
                };
                if refused
                    && *blobs_over
                    && !w.item5_alone()
                    && faces
                        .iter()
                        .flat_map(|(_, r)| r)
                        .all(|r| matches!(r, sfnt::Refusal::Refused(_)))
                {
                    println!(
                        "{shown}: verdict: other face rules (only item 5 refuses, but without it the blobs would exceed MAX_FILE_BLOBS)"
                    );
                } else {
                    println!("{shown}: verdict: {verdict}");
                }
            }
        }
    }
    println!(
        "summary: kind-0 records {}: item 5 alone {item5}, other face rules {other_rules}, all faces accepted {accepted}, not sfnt {not_sfnt}, not opened {unopened}",
        item5 + other_rules + accepted + not_sfnt + unopened
    );
    Ok(())
}

fn kinds(path: &str) -> Result<(), String> {
    let b = read(path)?;
    let l = layout_of(path, &b)?;
    for r in &l.records {
        let faces = b
            .get(r.range.start + 8..r.range.start + 12)
            .and_then(|w| w.try_into().ok())
            .map_or(0, u32::from_le_bytes);
        let section = if r.host { "host" } else { "data" };
        println!("{section} kind {} faces {faces} {}", r.kind, show(&r.name));
    }
    Ok(())
}

/// FONT-INV-5 item 3's selection: kind 0 in B by FONT-6 item 5 alone, kind 1 in A.
fn select_s(b_path: &str, a_path: &str) -> Result<Vec<Vec<u8>>, String> {
    let b = read(b_path)?;
    let lb = layout_of(b_path, &b)?;
    let a = read(a_path)?;
    let la = layout_of(a_path, &a)?;
    let mut out = Vec::new();
    for r in lb.records.iter().filter(|r| r.kind == 0) {
        let in_a = la
            .records
            .iter()
            .any(|x| x.host == r.host && x.name == r.name && x.kind == 1);
        if in_a && why_of(&file_of(&lb, r)).is_ok_and(|w| w.item5_alone()) {
            out.push(r.name.clone());
        }
    }
    Ok(out)
}

fn splice_names(base: &str, other: &str, names: &[Vec<u8>], out: &str) -> Result<(), String> {
    let b = read(base)?;
    let o = read(other)?;
    let (bytes, missing) = index::splice(&b, &o, names).map_err(|e| match e {
        SpliceError::Base => format!("{base}: fails the VMMFIDX1 reader check (section 4.2)"),
        SpliceError::Other => format!("{other}: fails the VMMFIDX1 reader check (section 4.2)"),
        SpliceError::Result => {
            "the spliced index would fail the reader check or exceed 48 MiB".to_string()
        }
    })?;
    for m in &missing {
        eprintln!(
            "not spliced (absent from one of the indexes, kept as in the unit's): {}",
            show(m)
        );
    }
    std::fs::write(out, &bytes).map_err(|e| format!("{out}: {e}"))?;
    println!(
        "{out}: {} bytes, {} of {} names spliced from {other}",
        bytes.len(),
        names.len() - missing.len(),
        names.len()
    );
    Ok(())
}

fn splice(base: &str, other: &str, names: &str, out: &str) -> Result<(), String> {
    let list = read(names)?;
    let names: Vec<Vec<u8>> = list
        .split(|&c| c == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l).to_vec())
        .filter(|l| !l.is_empty())
        .collect();
    splice_names(base, other, &names, out)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let got = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["why", index] => why(index, false),
        ["why", index, "--all"] => why(index, true),
        ["kinds", index] => kinds(index),
        ["select-s", b, a] => select_s(b, a).map(|names| {
            for n in names {
                println!("{}", show(&n));
            }
        }),
        ["make-s", b, a, out] => select_s(b, a).and_then(|names| {
            for n in &names {
                eprintln!("S takes A's record: {}", show(n));
            }
            splice_names(b, a, &names, out)
        }),
        ["splice", base, other, names, out] => splice(base, other, names, out),
        _ => Err("usage: fontidx_diag why <index> [--all] | kinds <index> | select-s <index-B> <index-A> | make-s <index-B> <index-A> <out-S> | splice <unit-index> <other-index> <names-file> <out-index>".to_string()),
    };
    match got {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fontidx_diag: {e}");
            ExitCode::FAILURE
        }
    }
}
