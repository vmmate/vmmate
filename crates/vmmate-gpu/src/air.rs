//! AIR first for DXBC compute shaders (BET-SHADER C2, executor wiring; plans/bet-shader-translation.md
//! stages C2/C4).
//!
//! A compute shader's pipeline is built once, in its `compute` slot (`Shader::build_compute`, on a
//! prewarm worker or at the first dispatch). With `VMMATE_AIR` on (the default; `0` is the kill
//! switch, read once per process) that build first asks vmmate-air for a one-function metallib
//! of the shader's own DXBC, translated with the options its MSL was translated with, loads it
//! with newLibraryWithData (no MSL front end) and builds the pipeline from it. Any failure falls
//! back to today's MSL build for that shader, with the reason counted:
//!
//! - the translator does not emit the shader yet, refuses it, or fails its own checks;
//! - its MSL is not byte-identical to the executor's (the AIR kernel would bind differently);
//! - Metal refuses the library, the function or the pipeline;
//! - AIR is off for the process: the self-test (`selftest::air`, the golden kernels run and
//!   compared once; started on a thread of its own when the executor creates its first DXBC
//!   compute shader, run by the first AIR build itself if that comes first) failed, or an AIR
//!   build saw Metal's compiler service interrupted (XPC_ERROR_CONNECTION_INTERRUPTED, the
//!   service crashed). After an interruption no shader is handed to the AIR loader again in this
//!   process, so one bad form costs one service restart, not one per shader; library and pipeline
//!   builds in flight on other threads at that moment are retried once by vmmate-metal
//!   (`retry_interrupted`), the AIR build itself is not (its shader builds from MSL instead).
//!
//! The self-test's 2 s limit bounds the GPU run only: a compiler-service hang while its golden
//! library or pipelines compile blocks every AIR build behind the self-test's OnceLock, as an
//! MSL compile hang blocks its own shader (no regression, not bounded here).
//!
//! Nothing reaches the app: the shader builds from MSL exactly as with the switch off. The choice
//! is made once per shader and its pipeline is cached in that shader's slot, so a pipeline is
//! never shared between an AIR and an MSL build (compute pipelines have no other cache; Metal's
//! own shader cache keys AIR functions by their HASH, the SHA-256 of their own module).
//!
//! Counters: the boundary columns `air_*` (vmmate-bstats, `VMMATE_BOUNDARY_STATS=1`), the
//! process totals in [`Stats`](crate::Stats) (`air_*` fields) and the fallback census by the
//! translator's own reason ([`fallback_reasons`]).

use crate::selftest;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use vmmate_air::air::AirTarget;
use vmmate_air::dxbc::Fallback;
use vmmate_bstats::col;
use vmmate_metal::{ComputePipeline, Device};

/// `VMMATE_AIR`, read once per process: on unless "0".
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(vmmate_air::enabled)
}

/// What the translator claims: AIR 2.6 / Metal 3.1 on a macOS 14 triple, which macOS 14 to 27
/// load (AIR-CHECK, 18 Nov) and every Apple GPU from M1 runs; float math as the MSL path
/// compiles it (VMMATE_MATH_SAFE).
pub(crate) fn target() -> AirTarget {
    AirTarget {
        safe_math: vmmate_metal::math_safe(),
        ..AirTarget::metal31()
    }
}

/// Test knob: how this process treats AIR from now on (integration tests and fault injection;
/// the product never sets it).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TestMode {
    /// The product's behaviour.
    Normal = 0,
    /// Build every compute shader from MSL, uncounted (the other arm of an AIR/MSL comparison).
    Msl = 1,
    /// Hand Metal a truncated metallib (a load failure).
    CorruptLibrary = 2,
    /// Treat the translator's MSL as different from the executor's (a bindings fallback).
    BindingsDiffer = 3,
    /// Fail the start-up self-test (only before it has run in this process).
    FailSelftest = 4,
    /// Look the kernel up under a name the library does not have (a refused function).
    WrongEntry = 5,
    /// Treat the AIR pipeline build as interrupted by a compiler-service crash.
    Interrupted = 6,
}

static MODE: AtomicU8 = AtomicU8::new(TestMode::Normal as u8);

/// Sets [`TestMode`] for compute pipelines built after the call.
#[doc(hidden)]
pub fn set_test_mode(m: TestMode) {
    MODE.store(m as u8, Ordering::Relaxed);
}

pub(crate) fn test_mode() -> TestMode {
    match MODE.load(Ordering::Relaxed) {
        1 => TestMode::Msl,
        2 => TestMode::CorruptLibrary,
        3 => TestMode::BindingsDiffer,
        4 => TestMode::FailSelftest,
        5 => TestMode::WrongEntry,
        6 => TestMode::Interrupted,
        _ => TestMode::Normal,
    }
}

/// Process totals (all executors): AIR builds and their time, the compile time they saved, the
/// fallbacks by class (the bstats columns' order), load failures, and the MSL compute builds the
/// saving is estimated from.
struct Counters {
    libs: AtomicU64,
    lib_us: AtomicU64,
    saved_us: AtomicU64,
    fallbacks: [AtomicU64; FB_CLASSES],
    load_failures: AtomicU64,
    msl_builds: AtomicU64,
    msl_build_us: AtomicU64,
}

const FB_CLASSES: usize = 5;
const FB_UNSUP: usize = 0;
const FB_REFUSED: usize = 1;
const FB_INTERNAL: usize = 2;
const FB_BIND: usize = 3;
const FB_SELFTEST: usize = 4;
const FB_COLS: [usize; FB_CLASSES] = [
    col::AIR_FB_UNSUP,
    col::AIR_FB_REFUSED,
    col::AIR_FB_INTERNAL,
    col::AIR_FB_BIND,
    col::AIR_FB_SELFTEST,
];

static COUNTERS: Counters = Counters {
    libs: AtomicU64::new(0),
    lib_us: AtomicU64::new(0),
    saved_us: AtomicU64::new(0),
    fallbacks: [const { AtomicU64::new(0) }; FB_CLASSES],
    load_failures: AtomicU64::new(0),
    msl_builds: AtomicU64::new(0),
    msl_build_us: AtomicU64::new(0),
};

/// Distinct reasons kept in the census; later ones count under "other".
const MAX_REASONS: usize = 64;
/// Translator errors and load failures logged per process.
const MAX_LOGGED: u64 = 8;

static LOGGED: AtomicU64 = AtomicU64::new(0);

/// An AIR build saw Metal's compiler service interrupted: AIR is off for the rest of the process.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

fn log(what: &str, e: &str) {
    if LOGGED.fetch_add(1, Ordering::Relaxed) < MAX_LOGGED {
        eprintln!("vmmate-gpu: {what}, shader kept on MSL: {e}");
    }
}

/// Starts the self-test on a thread of its own when the first executor starts (`VMMATE_AIR` on),
/// so the first compute build rarely waits for it; a build that comes first runs it itself.
pub(crate) fn start_selftest(dev: &Device) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !enabled() || test_mode() == TestMode::Msl {
        return;
    }
    ONCE.call_once(|| {
        let dev = dev.clone();
        let spawned = std::thread::Builder::new()
            .name("vmmate-gpu-airtest".into())
            .spawn(move || selftest::air(&dev));
        if let Err(e) = spawned {
            eprintln!("vmmate-gpu: AIR self-test thread: {e} (it runs at the first AIR build)");
        }
    });
}

static REASONS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

fn census(reason: &str) {
    let Ok(mut m) = REASONS.lock() else {
        return;
    };
    if let Some(n) = m.get_mut(reason) {
        *n += 1;
    } else if m.len() < MAX_REASONS {
        m.insert(reason.to_string(), 1);
    } else {
        *m.entry("other".to_string()).or_insert(0) += 1;
    }
}

fn fall_back(class: usize, reason: &str) {
    COUNTERS.fallbacks[class].fetch_add(1, Ordering::Relaxed);
    vmmate_bstats::unix::add(FB_COLS[class], 1);
    census(reason);
}

/// Fallbacks to MSL by reason, most frequent first (the translator's `Fallback::reason`,
/// `bindings`, `selftest`, or `load` for a library, function or pipeline Metal refused).
pub fn fallback_reasons() -> Vec<(String, u64)> {
    let mut v: Vec<_> = REASONS
        .lock()
        .map(|m| m.iter().map(|(k, &n)| (k.clone(), n)).collect())
        .unwrap_or_default();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

/// The process totals for [`Stats`](crate::Stats): AIR builds, their microseconds, the estimated
/// microseconds saved, fallbacks (all classes), load failures, and the self-test (0 not run,
/// 1 passed, 2 failed; 3 passed, then AIR went off after a compiler-service interruption).
pub(crate) fn totals() -> [u64; 6] {
    let r = |a: &AtomicU64| a.load(Ordering::Relaxed);
    [
        r(&COUNTERS.libs),
        r(&COUNTERS.lib_us),
        r(&COUNTERS.saved_us),
        COUNTERS.fallbacks.iter().map(r).sum(),
        r(&COUNTERS.load_failures),
        match (selftest::air_known(), INTERRUPTED.load(Ordering::Relaxed)) {
            (None, _) => 0,
            (Some(true), false) => 1,
            (Some(false), _) => 2,
            (Some(true), true) => 3,
        },
    ]
}

/// An MSL compute pipeline build of `us` microseconds (library and pipeline): the reference the
/// saving of later AIR builds is estimated from.
pub(crate) fn msl_built(us: u64) {
    COUNTERS.msl_builds.fetch_add(1, Ordering::Relaxed);
    COUNTERS.msl_build_us.fetch_add(us, Ordering::Relaxed);
}

/// An AIR build of `us` microseconds: counted, with the saving against the mean MSL compute build
/// so far (none until one was timed).
fn air_built(us: u64) {
    COUNTERS.libs.fetch_add(1, Ordering::Relaxed);
    COUNTERS.lib_us.fetch_add(us, Ordering::Relaxed);
    vmmate_bstats::unix::add(col::AIR_LIBS, 1);
    vmmate_bstats::unix::add(col::AIR_LIB_NS, us.saturating_mul(1000));
    let n = COUNTERS.msl_builds.load(Ordering::Relaxed);
    if let Some(mean) = COUNTERS.msl_build_us.load(Ordering::Relaxed).checked_div(n) {
        let saved = mean.saturating_sub(us);
        COUNTERS.saved_us.fetch_add(saved, Ordering::Relaxed);
        vmmate_bstats::unix::add(col::AIR_SAVED_NS, saved.saturating_mul(1000));
    }
}

/// The compute pipeline of `dxbc` built from AIR, or None: build it from `msl` (the reason was
/// counted). `opts` are the options `msl` was translated with, `entry` its kernel's name. The
/// caller holds an autorelease pool.
pub(crate) fn compute_pipeline(
    dev: &Device,
    dxbc: &[u8],
    opts: vmmate_dxbc::msl::Options,
    msl: &str,
    entry: &str,
) -> Option<ComputePipeline> {
    let mode = test_mode();
    if mode == TestMode::Msl {
        return None;
    }
    if INTERRUPTED.load(Ordering::Relaxed) {
        fall_back(FB_SELFTEST, "compiler-interrupted");
        return None;
    }
    if !selftest::air(dev) {
        fall_back(FB_SELFTEST, "selftest");
        return None;
    }
    // the loop budget (VMMATE_SHADER_LOOP_BUDGET) exists only in the MSL route: a kernel
    // whose loops spend it keeps that route, so no AIR kernel loops without bound
    if msl.contains("vmm_spin") {
        fall_back(FB_REFUSED, "loop budget");
        return None;
    }
    let start = Instant::now();
    let shader = match vmmate_air::dxbc::translate(dxbc, opts, &target()) {
        Ok(s) => s,
        Err(f) => {
            let class = match f {
                Fallback::Refused(_) => FB_REFUSED,
                Fallback::Internal(_) => FB_INTERNAL,
                Fallback::Stage | Fallback::Unsupported(_) => FB_UNSUP,
            };
            fall_back(class, f.reason());
            if let Fallback::Internal(e) = &f {
                log("AIR translator error", e);
            }
            return None;
        }
    };
    if shader.msl.source != msl || shader.msl.entry != entry || mode == TestMode::BindingsDiffer {
        fall_back(FB_BIND, "bindings");
        return None;
    }
    let mut lib = shader.metallib;
    if mode == TestMode::CorruptLibrary {
        lib.truncate(lib.len() / 2);
    }
    let name = if mode == TestMode::WrongEntry {
        "air_test_no_such_kernel"
    } else {
        entry
    };
    let built = dev.library_from_data(&lib).and_then(|l| {
        let f = l.function(name)?;
        if mode == TestMode::Interrupted {
            return Err("Compiler encountered XPC_ERROR_CONNECTION_INTERRUPTED (test)".into());
        }
        dev.new_compute_pipeline_once(&f)
    });
    match built {
        Ok(p) => {
            air_built(start.elapsed().as_micros() as u64);
            Some(p)
        }
        Err(e) => {
            COUNTERS.load_failures.fetch_add(1, Ordering::Relaxed);
            vmmate_bstats::unix::add(col::AIR_LOAD_FAIL, 1);
            if vmmate_metal::compiler_interrupted(&e) {
                if !INTERRUPTED.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "vmmate-gpu: Metal's compiler service was interrupted by an AIR build: \
                         AIR off for this process, compute shaders build from MSL ({e})"
                    );
                }
                census("load-interrupted");
            } else {
                census("load");
                log("AIR library refused", &e);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn census_caps_distinct_reasons() {
        for i in 0..(MAX_REASONS + 10) {
            census(&format!("air-test-reason-{i}"));
        }
        let all = fallback_reasons();
        assert!(all.len() <= MAX_REASONS + 1, "{} reasons", all.len());
        assert!(all.iter().any(|(k, n)| k == "other" && *n >= 10));
        assert!(
            all.windows(2).all(|w| w[0].1 >= w[1].1),
            "most frequent first"
        );
    }
}
