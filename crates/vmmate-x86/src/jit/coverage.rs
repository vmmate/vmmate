//! Coverage export for the emulator scoreboard (scripts/x86-coverage.py).
//!
//! `VMMATE_X86_HELPER_PROFILE=<dir>` (a path) makes each process write
//! `<dir>/<pid>-<x64|x86>.json`: every interpreter-helper form with its count (and how many had
//! a memory operand), every flag-helper evaluation, the image name, and (with instruction
//! counting, which a directory turns on, as does `VMMATE_X86_COUNT_INSNS=1`) the guest
//! instructions executed by generated code, the instructions only the run loop's interpreter
//! ran, and what was translated. Written at process and thread exit and every
//! `VMMATE_X86_HELPER_PROFILE_EVERY` ms (default 10000; 0: never) for processes that are
//! killed. Off by default: nothing is counted or emitted then.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Generated code adds each block's instruction count at entry (`Config::count_insns`).
pub static EXECUTED: AtomicU64 = AtomicU64::new(0);
/// Instructions the run loop's interpreter executed outside generated code.
pub static INTERP_STEPS: AtomicU64 = AtomicU64::new(0);
pub static TRANSLATED_BLOCKS: AtomicU64 = AtomicU64::new(0);
pub static TRANSLATED_INSNS: AtomicU64 = AtomicU64::new(0);
pub static TRANSLATED_HELPER_INSNS: AtomicU64 = AtomicU64::new(0);
/// Time in `Jit::compile` (translation, code install, write protection; ns), and in
/// `translate::translate` alone.
pub static COMPILE_NS: AtomicU64 = AtomicU64::new(0);
pub static TRANSLATE_NS: AtomicU64 = AtomicU64::new(0);
/// Blocks indexed as wide (spanning more than 64 guest pages: jumps threaded far apart).
pub static WIDE_BLOCKS: AtomicU64 = AtomicU64::new(0);
/// Instruction counting is on (set before the first translation).
pub static COUNTING: AtomicBool = AtomicBool::new(false);

static EXPORT: OnceLock<(String, &'static str)> = OnceLock::new();

/// Turn on the export into `dir` for emulator `emu` ("x64" / "x86"), with helper profiling
/// and instruction counting, and a writer thread every `every_ms` (0: none).
pub fn enable(dir: &str, emu: &'static str, every_ms: u64) {
    if EXPORT.set((dir.to_string(), emu)).is_err() {
        return;
    }
    super::HELPER_PROFILE.store(true, Relaxed);
    COUNTING.store(true, Relaxed);
    let _ = std::fs::create_dir_all(dir);
    if every_ms != 0 {
        let _ = std::thread::Builder::new()
            .name("vmmate-coverage".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(every_ms));
                    write(false);
                }
            });
    }
}

/// Whether the export is on.
pub fn enabled() -> bool {
    EXPORT.get().is_some()
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The Windows image this process runs: the first argument naming an .exe (Wine's loader
/// keeps it in argv), else argv[0].
fn image() -> String {
    let args: Vec<String> = std::env::args().collect();
    let exe = args
        .iter()
        .find(|a| a.to_ascii_lowercase().ends_with(".exe"))
        .or(args.first())
        .cloned()
        .unwrap_or_default();
    exe.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

fn is_flag_helper(k: &str) -> bool {
    k.starts_with("cond ") || k.starts_with("save_cf") || k.starts_with("materialize")
}

/// The export as JSON (`final_`: written at process exit).
pub fn json(emu: &str, final_: bool) -> String {
    let all = super::helper_profile_full();
    let counting = COUNTING.load(Relaxed);
    let mut interp = Vec::new();
    let mut flags = Vec::new();
    let (mut ni, mut nf) = (0u64, 0u64);
    for (k, n, mem) in &all {
        if is_flag_helper(k) {
            nf += n;
            flags.push(format!("{}: {n}", esc(k)));
        } else {
            ni += n;
            interp.push(format!("{}: {{\"count\": {n}, \"mem\": {mem}}}", esc(k)));
        }
    }
    let opt = |v: u64| {
        if counting {
            v.to_string()
        } else {
            "null".into()
        }
    };
    format!(
        "{{\"version\": 1, \"emulator\": {}, \"pid\": {}, \"image\": {}, \"final\": {final_},\n \
         \"executed_insns\": {}, \"interp_steps\": {}, \"interp_total\": {ni}, \"flag_helper_total\": {nf},\n \
         \"translated\": {{\"blocks\": {}, \"insns\": {}, \"helper_insns\": {}, \"compile_ns\": {}, \"translate_ns\": {}, \"wide_blocks\": {}}},\n \
         \"interp\": {{{}}},\n \"flag_helpers\": {{{}}}}}\n",
        esc(emu),
        std::process::id(),
        esc(&image()),
        opt(EXECUTED.load(Relaxed)),
        INTERP_STEPS.load(Relaxed),
        TRANSLATED_BLOCKS.load(Relaxed),
        TRANSLATED_INSNS.load(Relaxed),
        TRANSLATED_HELPER_INSNS.load(Relaxed),
        COMPILE_NS.load(Relaxed),
        TRANSLATE_NS.load(Relaxed),
        WIDE_BLOCKS.load(Relaxed),
        interp.join(", "),
        flags.join(", "),
    )
}

/// Write `<dir>/<pid>-<emu>.json` (atomically: a temporary file renamed over it).
pub fn write(final_: bool) {
    let Some((dir, emu)) = EXPORT.get() else {
        return;
    };
    let body = json(emu, final_);
    let path = format!("{dir}/{}-{emu}.json", std::process::id());
    let tmp = format!("{path}.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}
