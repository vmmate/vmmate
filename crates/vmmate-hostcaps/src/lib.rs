//! Host CPU capabilities, read once at run time (decided 2026-11-02: support and
//! optimise for M1 through M6 where possible rather than assuming M2).
//!
//! The one place that answers "what can this Mac's CPU do": the chip's generation and tier
//! (`machdep.cpu.brand_string`, `hw.cpufamily`), the ARM FEAT_* extensions
//! (`hw.optional.arm.FEAT_*`, macOS 12+; a name the kernel does not publish reads as absent),
//! the cores and caches of each performance level (`hw.perflevel<N>.*`: 0 = the fastest, P
//! cores; the last = E cores) and the line and page sizes. Nothing here assumes the M2 we test
//! on: code sizes thread pools from [`Host::performance_cores`] and gates instruction choices on
//! [`Features`]; M1 is the baseline every build must run on ([`M1_BASELINE`]); M6 and later
//! parse as a generation number and are treated by their features, never by name
//! (docs/designs/sota-apple-silicon.md, "Chip matrix M1–M6").
//!
//! GPU facts (Metal family, ray tracing, Metal 4) need Metal and live in vmmate-metal
//! (`Device::gpu_caps`).

use std::ffi::CStr;
use std::sync::OnceLock;

/// The FEAT_* names the M1 (apple-m1 = apple-a14 in LLVM) has and that VMMate's generated or
/// hand-written arm64 code may use without a check. Every later generation has them too.
pub const M1_BASELINE: &[&str] = &[
    "FEAT_LSE",
    "FEAT_LSE2",
    "FEAT_LRCPC",
    "FEAT_LRCPC2",
    "FEAT_FP16",
    "FEAT_DotProd",
    "FEAT_FHM",
    "FEAT_RDM",
    "FEAT_FlagM",
    "FEAT_FlagM2",
    "FEAT_FRINTTS",
    "FEAT_JSCVT",
    "FEAT_FCMA",
    "FEAT_SHA3",
    "FEAT_CRC32",
];

/// Chip tier from the brand string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Base,
    Pro,
    Max,
    Ultra,
    /// A suffix this build does not know (a future tier) or no brand string.
    Other,
}

/// Which Apple Silicon chip this is, as far as the names tell. Decisions use [`Features`] and the
/// core counts; this is for logs, reports and per-generation tuning tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    /// `machdep.cpu.brand_string`, e.g. "Apple M2" or "Apple M3 Max".
    pub brand: String,
    /// The M generation (1 = M1, ..., 6 = M6), from the brand, else from `hw.cpufamily`.
    pub generation: Option<u8>,
    pub tier: Tier,
    /// `hw.cpufamily` (mach/machine.h CPUFAMILY_ARM_*), 0 if unknown.
    pub cpufamily: u32,
}

/// One `hw.perflevel<N>` (0 = the performance cores).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerfLevel {
    /// "Performance" or "Efficiency" (the kernel's names; future levels keep theirs).
    pub name: String,
    pub physical: u32,
    pub logical: u32,
    pub l1i: u64,
    pub l1d: u64,
    /// The L2 of one cluster of this level, shared by `cpus_per_l2` cores.
    pub l2: u64,
    pub cpus_per_l2: u32,
}

/// The ARM extensions VMMate cares about (`hw.optional.arm.FEAT_*`). Anything else: [`feature`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Features {
    pub lse: bool,
    pub lse2: bool,
    pub lrcpc: bool,
    pub lrcpc2: bool,
    /// LDIAPP/STILP and friends (not reported by M1–M2).
    pub lrcpc3: bool,
    pub fp16: bool,
    pub bf16: bool,
    pub i8mm: bool,
    pub dotprod: bool,
    pub flagm2: bool,
    /// Alternate floating-point behaviour (x86-like FPCR.AH/FIZ, helps SSE emulation).
    pub afp: bool,
    pub ecv: bool,
    pub wfxt: bool,
    /// Common short sequences (ABS, CNT, CTZ, SMAX, UMIN on GPRs).
    pub cssc: bool,
    pub sme: bool,
    pub sme2: bool,
    pub sme2p1: bool,
}

impl Features {
    fn read() -> Features {
        Features {
            lse: feature("FEAT_LSE"),
            lse2: feature("FEAT_LSE2"),
            lrcpc: feature("FEAT_LRCPC"),
            lrcpc2: feature("FEAT_LRCPC2"),
            lrcpc3: feature("FEAT_LRCPC3"),
            fp16: feature("FEAT_FP16"),
            bf16: feature("FEAT_BF16"),
            i8mm: feature("FEAT_I8MM"),
            dotprod: feature("FEAT_DotProd"),
            flagm2: feature("FEAT_FlagM2"),
            afp: feature("FEAT_AFP"),
            ecv: feature("FEAT_ECV"),
            wfxt: feature("FEAT_WFxT"),
            cssc: feature("FEAT_CSSC"),
            sme: feature("FEAT_SME"),
            sme2: feature("FEAT_SME2"),
            sme2p1: feature("FEAT_SME2p1"),
        }
    }
}

/// Everything above, read once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub chip: Chip,
    /// `hw.perflevel0..` (empty when the kernel has no perflevels: a VM or an old macOS).
    pub perf_levels: Vec<PerfLevel>,
    pub logical: u32,
    pub physical: u32,
    /// `hw.cachelinesize` (128 on every Apple Silicon chip so far).
    pub cache_line: u32,
    /// `hw.pagesize` (16 KiB).
    pub page: u32,
    pub memory: u64,
    pub features: Features,
}

impl Host {
    pub fn detect() -> Host {
        let logical = sysctl_u64(c"hw.logicalcpu")
            .map(|n| n as u32)
            .or_else(|| {
                std::thread::available_parallelism()
                    .ok()
                    .map(|n| n.get() as u32)
            })
            .unwrap_or(1)
            .max(1);
        let nlevels = sysctl_u64(c"hw.nperflevels").unwrap_or(0).min(8) as u32;
        let perf_levels = (0..nlevels)
            .filter_map(|i| {
                let k = |f: &str| format!("hw.perflevel{i}.{f}");
                Some(PerfLevel {
                    name: sysctl_string_by(&k("name")).unwrap_or_default(),
                    physical: sysctl_u64_by(&k("physicalcpu"))? as u32,
                    logical: sysctl_u64_by(&k("logicalcpu"))? as u32,
                    l1i: sysctl_u64_by(&k("l1icachesize")).unwrap_or(0),
                    l1d: sysctl_u64_by(&k("l1dcachesize")).unwrap_or(0),
                    l2: sysctl_u64_by(&k("l2cachesize")).unwrap_or(0),
                    cpus_per_l2: sysctl_u64_by(&k("cpusperl2")).unwrap_or(0) as u32,
                })
            })
            .collect();
        let brand = sysctl_string(c"machdep.cpu.brand_string").unwrap_or_default();
        let cpufamily = sysctl_u64(c"hw.cpufamily").unwrap_or(0) as u32;
        let (gen_brand, tier) = parse_brand(&brand);
        Host {
            chip: Chip {
                generation: gen_brand.or_else(|| generation_of_cpufamily(cpufamily)),
                brand,
                tier,
                cpufamily,
            },
            perf_levels,
            logical,
            physical: sysctl_u64(c"hw.physicalcpu").map_or(logical, |n| n as u32),
            cache_line: sysctl_u64(c"hw.cachelinesize").map_or(128, |n| n as u32),
            page: sysctl_u64(c"hw.pagesize").map_or(16384, |n| n as u32),
            memory: sysctl_u64(c"hw.memsize").unwrap_or(0),
            features: Features::read(),
        }
    }

    /// Logical CPUs of the fastest level (the P cores); all CPUs when there are no perflevels.
    /// M1/M2 base: 4, M3 base: 4, M4 base: 4, M5 base: 4, Pro/Max: 6-12 (see the chip matrix).
    pub fn performance_cores(&self) -> u32 {
        self.perf_levels
            .first()
            .map_or(self.logical, |l| l.logical)
            .max(1)
    }

    /// Logical CPUs of the other levels (the E cores; 0 without perflevels).
    pub fn efficiency_cores(&self) -> u32 {
        self.perf_levels.iter().skip(1).map(|l| l.logical).sum()
    }

    /// The [`M1_BASELINE`] names this CPU lacks (empty on every Apple Silicon Mac; a VM or an
    /// emulator may hide some).
    pub fn missing_baseline(&self) -> Vec<&'static str> {
        M1_BASELINE
            .iter()
            .copied()
            .filter(|f| !feature(f))
            .collect()
    }
}

/// The host, read on first use.
pub fn host() -> &'static Host {
    static H: OnceLock<Host> = OnceLock::new();
    H.get_or_init(Host::detect)
}

/// Whether `hw.optional.arm.<name>` reads non-zero (e.g. "FEAT_SME2"). A name this macOS does
/// not publish (an older kernel, an extension newer than it) reads as absent, never as an error.
pub fn feature(name: &str) -> bool {
    sysctl_u64_by(&format!("hw.optional.arm.{name}")).is_some_and(|v| v != 0)
}

/// Whether FPCR.FZ flushes denormals on the calling thread: FZ set around one multiply with a
/// denormal input (1e-310 * 2^60, nonzero unless flushed), FPCR restored after; a few
/// nanoseconds. Measured on M2: a thread in Apple's x86-64
/// compatibility mode (`thread_set_x86_64_compat`, hardware TSO) accepts FZ and reads it back,
/// but flushes neither inputs nor outputs; outside that mode FZ flushes both. Other chips are
/// unverified, so callers probe on the thread whose mode they care about.
#[cfg(target_arch = "aarch64")]
pub fn fz_flushes() -> bool {
    let r: f64;
    let (a, b) = (
        std::hint::black_box(1e-310f64),
        std::hint::black_box(1_152_921_504_606_846_976.0f64),
    );
    // SAFETY: FPCR is this thread's; FZ alone is set (no trap enable) and the old value is
    // restored before the block ends.
    unsafe {
        std::arch::asm!(
            "mrs {old}, fpcr",
            "orr {w}, {old}, #0x1000000",
            "msr fpcr, {w}",
            "fmul {r:d}, {a:d}, {b:d}",
            "msr fpcr, {old}",
            old = out(reg) _,
            w = out(reg) _,
            r = lateout(vreg) r,
            a = in(vreg) a,
            b = in(vreg) b,
            options(nostack),
        );
    }
    r == 0.0
}

/// Whether the calling thread has Apple's AFPCR (s3_6_c15_c2_5) with x86's flushing controls:
/// AFPCR.DAZ (bit 0) flushes denormal inputs only and AFPCR.FTZ (bit 1) denormal results only
/// (each checked both ways).
/// Asahi documents it (ACTLR_EL1 bit 5, "Apple FP extensions": FPCR.FZ becomes a don't care,
/// replaced by AFPCR.DAZ and AFPCR.FTZ); measured on M2: present on a thread in Apple's
/// x86-64 compatibility mode (exact for each control, per thread, kept across signal delivery,
/// an MSR `17 ns), SIGILL outside it. A SIGILL here is caught (a handler for the probing thread
/// only, installed for the probe's few instructions; another thread's SIGILL in that window
/// gets the previous handler back and re-faults into it) and means no. AFPCR is restored.
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub fn afpcr_works() -> bool {
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    static PROBING: AtomicUsize = AtomicUsize::new(0);
    static FAULTS: AtomicU32 = AtomicU32::new(0);
    static mut OLD: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    extern "C" fn on_ill(_: libc::c_int, _: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        // SAFETY: the kernel's ucontext of this thread; OLD was stored before this handler.
        unsafe {
            if libc::pthread_self() as usize == PROBING.load(Ordering::Relaxed) {
                (*(*(ctx as *mut libc::ucontext_t)).uc_mcontext).__ss.__pc += 4;
                FAULTS.fetch_add(1, Ordering::Relaxed);
            } else {
                libc::sigaction(libc::SIGILL, (&raw const OLD).cast(), std::ptr::null_mut());
            }
        }
    }
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (din, dout, kin, kout): (f64, f64, f64, f64);
    // SAFETY: a SIGILL handler for this thread's probe, the previous one put back after; AFPCR
    // and FPCR are this thread's (no trap enable), restored before the block ends.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction =
            on_ill as extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) as usize;
        sa.sa_flags = libc::SA_SIGINFO;
        FAULTS.store(0, Ordering::Relaxed);
        PROBING.store(libc::pthread_self() as usize, Ordering::Relaxed);
        // OLD is read before the new handler goes in: XNU installs it before writing the old
        // one back, so another thread's SIGILL in between would restore an unset OLD
        libc::sigaction(libc::SIGILL, std::ptr::null(), (&raw mut OLD).cast());
        libc::sigaction(libc::SIGILL, &sa, std::ptr::null_mut());
        std::arch::asm!(
            "mrs {old}, s3_6_c15_c2_5",
            "mov {w}, #1",
            "msr s3_6_c15_c2_5, {w}",
            "fmul {din:d}, {a:d}, {b:d}",
            "fmul {kout:d}, {c:d}, {d:d}",
            "mov {w}, #2",
            "msr s3_6_c15_c2_5, {w}",
            "fmul {dout:d}, {c:d}, {d:d}",
            "fmul {kin:d}, {a:d}, {b:d}",
            "msr s3_6_c15_c2_5, {old}",
            old = out(reg) _,
            w = out(reg) _,
            din = lateout(vreg) din,
            dout = lateout(vreg) dout,
            kin = lateout(vreg) kin,
            kout = lateout(vreg) kout,
            a = in(vreg) std::hint::black_box(1e-310f64),
            b = in(vreg) std::hint::black_box(1_152_921_504_606_846_976.0f64),
            c = in(vreg) std::hint::black_box(f64::from_bits(0x0010_0000_0000_0000)),
            d = in(vreg) std::hint::black_box(0.5f64),
            options(nostack),
        );
        libc::sigaction(libc::SIGILL, (&raw const OLD).cast(), std::ptr::null_mut());
        PROBING.store(0, Ordering::Relaxed);
    }
    // DAZ flushes the input and keeps a denormal result; FTZ flushes the result and keeps a
    // denormal input (bits compared: kin and kout are denormals, never 0)
    FAULTS.load(Ordering::Relaxed) == 0
        && din == 0.0
        && dout == 0.0
        && kin.to_bits() != 0
        && kout.to_bits() != 0
}

/// [`afpcr_works`] elsewhere: no AFPCR.
#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
pub fn afpcr_works() -> bool {
    false
}

/// [`fz_flushes`] on other architectures: no Apple compatibility mode to probe.
#[cfg(not(target_arch = "aarch64"))]
pub fn fz_flushes() -> bool {
    true
}

/// "Apple M3 Max" -> (Some(3), Max); "Apple M2" -> (Some(2), Base); "Apple M2 (Virtual)" ->
/// (Some(2), Base); anything else -> (None, Other).
pub fn parse_brand(brand: &str) -> (Option<u8>, Tier) {
    let Some(rest) = brand.trim().strip_prefix("Apple M") else {
        return (None, Tier::Other);
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let Ok(generation) = digits.parse::<u8>() else {
        return (None, Tier::Other);
    };
    let tier = match rest[digits.len()..].split_whitespace().next() {
        None => Tier::Base,
        Some(w) if w.starts_with('(') => Tier::Base,
        Some("Pro") => Tier::Pro,
        Some("Max") => Tier::Max,
        Some("Ultra") => Tier::Ultra,
        Some(_) => Tier::Other,
    };
    (Some(generation), tier)
}

/// `hw.cpufamily` -> M generation, for the families mach/machine.h names that are Macs (the
/// M1 and M2 families cover every tier; M3 and M4 have one per die). Unknown -> None.
pub fn generation_of_cpufamily(f: u32) -> Option<u8> {
    Some(match f {
        0x1b58_8bb3 => 1, // FIRESTORM_ICESTORM (M1, M1 Pro/Max/Ultra; also A14)
        0xda33_d83d => 2, // BLIZZARD_AVALANCHE (M2 family; also A15)
        0xfa33_415e | 0x5f4d_ea93 | 0x7201_5832 => 3, // IBIZA (M3), LOBOS (M3 Pro), PALMA (M3 Max)
        0x6f51_29ac | 0x17d5_b93a => 4, // DONAN (M4), BRAVA (M4 Pro/Max)
        _ => return None,
    })
}

/// A numeric sysctl (4- or 8-byte value). None off macOS.
#[cfg(not(target_os = "macos"))]
pub fn sysctl_u64(_name: &CStr) -> Option<u64> {
    None
}

/// A string sysctl. None off macOS.
#[cfg(not(target_os = "macos"))]
pub fn sysctl_string(_name: &CStr) -> Option<String> {
    None
}

/// A numeric sysctl (4- or 8-byte value).
#[cfg(target_os = "macos")]
pub fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    // SAFETY: a NUL-terminated name and an 8-byte writable buffer whose size is passed.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    match (r, len) {
        (0, 4) => Some(u64::from(u32::from_ne_bytes(buf[..4].try_into().ok()?))),
        (0, 8) => Some(u64::from_ne_bytes(buf)),
        _ => None,
    }
}

/// A string sysctl, without its NUL.
#[cfg(target_os = "macos")]
pub fn sysctl_string(name: &CStr) -> Option<String> {
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    // SAFETY: a NUL-terminated name and a 256-byte writable buffer whose size is passed.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    let s = &buf[..len.min(buf.len())];
    let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
    String::from_utf8(s[..end].to_vec()).ok()
}

fn sysctl_u64_by(name: &str) -> Option<u64> {
    sysctl_u64(&std::ffi::CString::new(name).ok()?)
}

fn sysctl_string_by(name: &str) -> Option<String> {
    sysctl_string(&std::ffi::CString::new(name).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cputopo_m1_floor_is_the_baseline_plus_crypto() {
        const CRYPTO: &[&str] = &[
            "FEAT_AES",
            "FEAT_PMULL",
            "FEAT_SHA1",
            "FEAT_SHA256",
            "FEAT_SHA512",
        ];
        for name in vmmate_cputopo::arm::M1_FLOOR {
            assert!(
                M1_BASELINE.contains(name) || CRYPTO.contains(name),
                "{name} is not an M1 feature here"
            );
        }
    }

    #[test]
    fn brands() {
        assert_eq!(parse_brand("Apple M1"), (Some(1), Tier::Base));
        assert_eq!(parse_brand("Apple M2"), (Some(2), Tier::Base));
        assert_eq!(parse_brand("Apple M3 Pro"), (Some(3), Tier::Pro));
        assert_eq!(parse_brand("Apple M4 Max"), (Some(4), Tier::Max));
        assert_eq!(parse_brand("Apple M1 Ultra"), (Some(1), Tier::Ultra));
        assert_eq!(parse_brand("Apple M2 (Virtual)"), (Some(2), Tier::Base));
        assert_eq!(parse_brand("Apple M6 Hyper"), (Some(6), Tier::Other));
        assert_eq!(parse_brand("Apple M12"), (Some(12), Tier::Base));
        assert_eq!(parse_brand("Intel(R) Core(TM) i7"), (None, Tier::Other));
        assert_eq!(parse_brand("Apple Mx"), (None, Tier::Other));
        assert_eq!(parse_brand(""), (None, Tier::Other));
    }

    #[test]
    fn cpufamilies() {
        assert_eq!(generation_of_cpufamily(0x1b58_8bb3), Some(1));
        assert_eq!(generation_of_cpufamily(0xda33_d83d), Some(2));
        assert_eq!(generation_of_cpufamily(0x7201_5832), Some(3));
        assert_eq!(generation_of_cpufamily(0x17d5_b93a), Some(4));
        assert_eq!(generation_of_cpufamily(0), None);
    }

    #[test]
    fn missing_sysctls_read_as_absent() {
        assert!(!feature("FEAT_NOT_A_REAL_EXTENSION"));
        assert!(!feature("bad\0name"));
        assert_eq!(sysctl_u64(c"hw.no_such_value"), None);
    }

    /// Invariants that hold on every Apple Silicon Mac (M1..), checked on whatever runs the test.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn host_is_sane_on_any_apple_silicon() {
        let h = host();
        assert!(h.logical >= 1 && h.physical >= 1 && h.physical <= h.logical);
        assert!(h.cache_line >= 64 && h.cache_line.is_power_of_two());
        assert!(h.page >= 4096 && h.page.is_power_of_two());
        assert!(h.memory > 0);
        assert!(h.performance_cores() >= 1 && h.performance_cores() <= h.logical);
        if !h.perf_levels.is_empty() {
            let sum: u32 = h.perf_levels.iter().map(|l| l.logical).sum();
            assert_eq!(sum, h.logical, "perflevels {:?}", h.perf_levels);
            assert_eq!(h.performance_cores() + h.efficiency_cores(), h.logical);
        }
        // M1 is the baseline: every Apple Silicon Mac has these (a VM may hide some, but the
        // test machines are bare metal)
        assert_eq!(h.missing_baseline(), Vec::<&str>::new());
        let f = h.features;
        assert!(f.lse && f.lse2 && f.lrcpc && f.lrcpc2 && f.fp16 && f.dotprod);
        // outside Apple's x86-64 compatibility mode FPCR.FZ flushes (fz_flushes) and AFPCR is
        // absent (its SIGILL caught, twice: the handler is put back each time)
        assert!(fz_flushes());
        assert!(!afpcr_works());
        assert!(!afpcr_works());
        // SME2 implies SME
        assert!(!f.sme2 || f.sme);
        if let Some(g) = h.chip.generation {
            assert!(g >= 1);
            // features by generation (LLVM AArch64Processors.td): M2+ has BF16/I8MM, M4+ SME2
            if g >= 2 {
                assert!(f.bf16 && f.i8mm, "{:?} {f:?}", h.chip);
            }
            if g >= 4 {
                assert!(f.sme && f.sme2, "{:?} {f:?}", h.chip);
            }
        }
    }
}
