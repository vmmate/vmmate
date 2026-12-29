//! Score function discovery against the ground-truth corpus (corpus/README.md) and time it.
//!
//!   cargo run --release -p vmmate-x86-funcdisc --example eval -- <corpus-dir> [--no-pdata] [--no-hints]
//!   cargo run --release -p vmmate-x86-funcdisc --example eval -- --pe <file.exe|dll> ...
//!
//! With a corpus directory it reads every `<name>.stripped.{exe,dll}` beside `<name>.truth.tsv`
//! and prints one TSV row per binary plus totals per architecture: precision and recall of
//! function starts (all reported functions, and those of High or Medium confidence; the
//! verifiable precision counts only starts the truth can judge: a truth start, or a start inside
//! a function the truth sizes; the truth has no rows for library code without symbols or debug
//! info, so the plain precision counts every start in such a gap as false), exact extents
//! where the truth has a size, and the cost in ms per MB of executable bytes. Truth kinds: `func`
//! and `thunk` count as functions; `cold` fragments are neutral (neither a hit nor a false
//! start); `other` (data in code) counts as a false start when reported.
//! With `--pe` it prints what was found in images with no ground truth.

use std::collections::HashMap;
use std::path::Path;

use vmmate_x86_funcdisc::{Confidence, Flags, Mode, Options, PeMemory, Sources, analyze};

#[derive(Default, Clone, Copy)]
struct Score {
    truth: u64,
    reported: u64,
    hit: u64,
    reported_hm: u64,
    hit_hm: u64,
    /// reported starts inside a sized truth function (not at its start): certain false starts
    wrong: u64,
    unknown: u64,
    sized: u64,
    exact: u64,
    exec_bytes: u64,
    micros: u64,
}

impl Score {
    fn add(&mut self, o: &Score) {
        self.truth += o.truth;
        self.reported += o.reported;
        self.hit += o.hit;
        self.reported_hm += o.reported_hm;
        self.hit_hm += o.hit_hm;
        self.wrong += o.wrong;
        self.unknown += o.unknown;
        self.sized += o.sized;
        self.exact += o.exact;
        self.exec_bytes += o.exec_bytes;
        self.micros += o.micros;
    }
    fn row(&self, name: &str) -> String {
        let pct = |a: u64, b: u64| {
            if b == 0 {
                "-".to_string()
            } else {
                format!("{:.2}", 100.0 * a as f64 / b as f64)
            }
        };
        format!(
            "{name}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.2}",
            self.truth,
            self.reported,
            pct(self.hit, self.reported),
            pct(self.hit, self.hit + self.wrong),
            pct(self.hit, self.truth),
            pct(self.hit_hm, self.reported_hm),
            pct(self.hit_hm, self.truth),
            self.unknown,
            pct(self.exact, self.sized),
            self.exec_bytes,
            self.micros as f64 / 1000.0 / (self.exec_bytes as f64 / 1048576.0).max(1e-9),
        )
    }
}

const HEADER: &str = "binary\ttruth\treported\tprecision%\tprecision_verifiable%\trecall%\tprecision_hm%\trecall_hm%\tunknown\textent_exact%\texec_bytes\tms_per_MB";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut opts = Options::default();
    if args.iter().any(|a| a == "--no-pdata") {
        opts.pdata = false;
    }
    if args.iter().any(|a| a == "--no-hints") {
        opts.hints = false;
    }
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    if args.iter().any(|a| a == "--dump") {
        for f in files {
            let data = std::fs::read(f).expect("read");
            let m = PeMemory::from_file(&data).expect("pe");
            let a = analyze(&m, &opts);
            for f in &a.functions {
                let c = &a.cfgs[&f.entry];
                if std::env::var_os("EVAL_INDIRECT").is_some() {
                    for b in c
                        .blocks
                        .iter()
                        .filter(|b| b.term == vmmate_x86_funcdisc::Term::Indirect)
                    {
                        println!("INDIRECT {:#x} fn {:#x}", b.end, f.entry);
                    }
                    continue;
                }
                println!(
                    "{:#x}\t{:?}\t{:?}\t{:?}\t{:?}\tblocks={}\tcalls={}\ttails={:x?}\tranges={:x?}",
                    f.entry - m.base,
                    f.sources,
                    f.confidence,
                    f.flags,
                    c.status,
                    c.blocks.len(),
                    c.calls.len(),
                    c.tail_calls,
                    f.ranges
                        .iter()
                        .map(|r| (r.0 - m.base, r.1 - m.base))
                        .collect::<Vec<_>>()
                );
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--pe") {
        println!(
            "binary\tarch\texec_bytes\tfunctions\thigh\tmedium\tlow\tunknown\tpdata\tno_unwind\ttables\tincomplete\thints\tms\tms_per_MB\twork_insns\tout_of_budget"
        );
        for f in files {
            pe_report(Path::new(f), &opts);
        }
        return;
    }
    let Some(dir) = files.first() else {
        eprintln!("usage: eval <corpus-dir> [--no-pdata] [--no-hints] | eval --pe <file>...");
        std::process::exit(2);
    };
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .expect("corpus dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".stripped."))
        .collect();
    names.sort();
    println!("{HEADER}");
    let mut totals: HashMap<&'static str, Score> = HashMap::new();
    for n in names {
        let stem = n.split(".stripped.").next().unwrap_or(&n).to_string();
        let truth = Path::new(dir.as_str()).join(format!("{stem}.truth.tsv"));
        let Ok(t) = std::fs::read_to_string(&truth) else {
            continue;
        };
        let data = std::fs::read(Path::new(dir.as_str()).join(&n)).expect("read binary");
        let Ok(m) = PeMemory::from_file(&data) else {
            eprintln!("{n}: not a PE we analyse");
            continue;
        };
        let a = analyze(&m, &opts);
        let mut kind: HashMap<u64, (&str, Option<u64>)> = HashMap::new();
        for line in t.lines().skip(1) {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 3 {
                continue;
            }
            let Ok(rva) = u64::from_str_radix(f[0].trim_start_matches("0x"), 16) else {
                continue;
            };
            kind.insert(m.base + rva, (f[2], f[1].parse().ok()));
        }
        let mut s = Score {
            exec_bytes: a.stats.exec_bytes,
            micros: a.stats.micros,
            ..Score::default()
        };
        let mut sized: Vec<(u64, u64)> = kind
            .iter()
            .filter_map(|(&va, &(k, sz))| (k != "other").then_some((va, sz?)))
            .collect();
        sized.sort_unstable();
        s.truth = kind
            .values()
            .filter(|(k, _)| matches!(*k, "func" | "thunk"))
            .count() as u64;
        for f in &a.functions {
            if f.confidence == Confidence::Unknown {
                s.unknown += 1;
                continue;
            }
            let k = kind.get(&f.entry).map(|x| x.0);
            if k == Some("cold") {
                continue;
            }
            let hit = matches!(k, Some("func" | "thunk"));
            if !hit {
                let i = sized.partition_point(|&(s, _)| s <= f.entry);
                if i > 0 && f.entry < sized[i - 1].0 + sized[i - 1].1 || k == Some("other") {
                    s.wrong += 1;
                }
            }
            let hm = f.confidence >= Confidence::Medium;
            s.reported += 1;
            s.hit += hit as u64;
            s.reported_hm += hm as u64;
            s.hit_hm += (hit && hm) as u64;
            if let Some((_, Some(size))) = kind.get(&f.entry)
                && hit
                && *size > 0
            {
                s.sized += 1;
                let end = f
                    .ranges
                    .iter()
                    .find(|r| r.0 <= f.entry && f.entry < r.1)
                    .map(|r| r.1);
                s.exact += (end == Some(f.entry + size)) as u64;
            }
        }
        if std::env::var_os("EVAL_VERBOSE").is_some() {
            for f in &a.functions {
                let k = kind.get(&f.entry).map(|x| x.0);
                if f.confidence != Confidence::Unknown
                    && !matches!(k, Some("func" | "thunk" | "cold"))
                {
                    eprintln!(
                        "{n}\tFP\t{:#x}\t{:?}\t{:?}",
                        f.entry - m.base,
                        f.sources,
                        f.confidence
                    );
                }
                if f.confidence == Confidence::Unknown {
                    eprintln!(
                        "{n}\tUNKNOWN\t{:#x}\t{:?}\t{:?}",
                        f.entry - m.base,
                        f.sources,
                        a.cfgs.get(&f.entry).map(|c| c.status)
                    );
                }
            }
            let found: std::collections::HashSet<u64> = a
                .functions
                .iter()
                .filter(|f| f.confidence != Confidence::Unknown)
                .map(|f| f.entry)
                .collect();
            for (va, (k, _)) in &kind {
                if matches!(*k, "func" | "thunk") && !found.contains(va) {
                    eprintln!("{n}\tFN\t{:#x}\t{k}", va - m.base);
                }
            }
        }
        println!("{}", s.row(&stem));
        let arch = if m.mode == Mode::X64 {
            "TOTAL x64"
        } else {
            "TOTAL x86"
        };
        totals.entry(arch).or_default().add(&s);
    }
    let mut keys: Vec<_> = totals.keys().copied().collect();
    keys.sort();
    for k in keys {
        println!("{}", totals[k].row(k));
    }
}

fn pe_report(path: &Path, opts: &Options) {
    let Ok(data) = std::fs::read(path) else {
        eprintln!("{}: unreadable", path.display());
        return;
    };
    let Ok(m) = PeMemory::from_file(&data) else {
        eprintln!("{}: not an i386/AMD64 PE", path.display());
        return;
    };
    let a = analyze(&m, opts);
    let c = |x: Confidence| a.functions.iter().filter(|f| f.confidence == x).count();
    let pdata = a
        .functions
        .iter()
        .filter(|f| f.sources.contains(Sources::PDATA))
        .count();
    let nounw = a
        .functions
        .iter()
        .filter(|f| f.flags.contains(Flags::NO_UNWIND))
        .count();
    let ms = a.stats.micros as f64 / 1000.0;
    println!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.1}\t{:.1}\t{}\t{}",
        path.file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        if m.mode == Mode::X64 { "x64" } else { "x86" },
        a.stats.exec_bytes,
        a.functions.len(),
        c(Confidence::High),
        c(Confidence::Medium),
        c(Confidence::Low),
        c(Confidence::Unknown),
        pdata,
        nounw,
        a.stats.tables,
        a.stats.incomplete,
        a.stats.hints_accepted,
        ms,
        ms / (a.stats.exec_bytes as f64 / 1048576.0),
        a.stats.work_insns,
        a.stats.out_of_budget,
    );
    if std::env::var_os("EVAL_VERBOSE").is_some() {
        eprintln!("{:?}", a.stats);
    }
}
