//! CPUID, `IsProcessorFeaturePresent` and the XSTATE report from one profile table
//! (docs/designs/x86-avx.md §4.1, §6).
//!
//! Every feature bit the emulator can report is one [`Feature`] row naming the test suites that
//! prove its instructions run (a `tests/<suite>.rs` of this crate, or `unit:<name>` for a unit
//! test in `src/`); `tests/cpuid_policy.rs` fails when a profile reports a bit whose suite does
//! not exist. A [`Profile`] is a named, coherent part: its feature list, its signature and its
//! leaf ranges. CPUID ([`cpuid`]), the PF_* mask the PE sides return from
//! `BTCpu64IsProcessorFeaturePresent`/`BTCpuIsProcessorFeaturePresent` ([`pf_mask`]) and the
//! XSTATE features the OS view may report ([`xstate_features`]) all come from it, so they
//! cannot disagree.
//!
//! The default profile is [`Profile::Current`]: byte for byte the CPUID the emulator reported
//! before this table existed (the unit test `current_is_byte_identical` keeps a frozen copy of
//! that code and compares every leaf and subleaf). New bits and the model change live in
//! [`Profile::Avx2`] until the block's app A/B makes it the default (x86-avx.md §6 rollout,
//! as new CPUID bits move apps onto other paths).
//!
//! Selection: `VMMATE_X86_CPUID=current|sse42|avx|avx2|avx2-nocrypto|legacy`. The older
//! `VMMATE_X86_AVX=0` / `=legacy` diagnostics map to [`Profile::CurrentNoAvx`] (CPUID hides the
//! AVX family; PF_* follow it, so no PF_AVX with an XGETBV that #UDs) and [`Profile::Legacy`].
//! `VMMATE_X86_CPUID_TRACE=1` logs each distinct leaf/subleaf a process queries, XGETBV and
//! (from the PE sides, through [`trace_pf`]) each IsProcessorFeaturePresent query: which checks
//! a title makes before it picks a code path (x86-avx.md M0).
//!
//! Written from the Intel SDM vol. 2A (CPUID) and Windows' documented PF_* constants.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use vmmate_cputopo::VmmCpu;
use vmmate_cputopo::x86::{self, Hybrid};

/// A CPUID output register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    Eax,
    Ebx,
    Ecx,
    Edx,
}

/// One reportable feature bit.
#[derive(Clone, Copy, Debug)]
pub struct Feature {
    pub name: &'static str,
    pub leaf: u32,
    pub sub: u32,
    pub reg: Reg,
    pub bit: u8,
    /// The PF_* processor feature Windows reports for it (when it has one).
    pub pf: Option<u8>,
    /// Test suites that execute this feature's instructions: `tests/<name>.rs` of this crate,
    /// or `unit:<test fn>` in `src/`.
    pub suites: &'static [&'static str],
}

const fn f(
    name: &'static str,
    leaf: u32,
    reg: Reg,
    bit: u8,
    pf: Option<u8>,
    suites: &'static [&'static str],
) -> Feature {
    Feature {
        name,
        leaf,
        sub: 0,
        reg,
        bit,
        pf,
        suites,
    }
}

/// Windows PF_* numbers (winnt.h).
pub mod pf {
    pub const COMPARE_EXCHANGE_DOUBLE: u8 = 2;
    pub const MMX: u8 = 3;
    pub const XMMI: u8 = 6;
    pub const RDTSC: u8 = 8;
    pub const XMMI64: u8 = 10;
    pub const NX: u8 = 12;
    pub const SSE3: u8 = 13;
    pub const COMPARE_EXCHANGE128: u8 = 14;
    pub const XSAVE_ENABLED: u8 = 17;
    pub const RDRAND: u8 = 28;
    pub const RDTSCP: u8 = 32;
    pub const SSSE3: u8 = 36;
    pub const SSE4_1: u8 = 37;
    pub const SSE4_2: u8 = 38;
    pub const AVX: u8 = 39;
    pub const AVX2: u8 = 40;
    pub const ERMS: u8 = 42;
}

use Reg::{Ebx, Ecx, Edx};

/// Every bit any profile may report. Rows without a PF_* number have none in Windows.
#[rustfmt::skip]
pub const FEATURES: &[Feature] = &[
    // leaf 1 EDX
    f("fpu", 1, Edx, 0, None, &["x87", "x87_exact"]),
    f("tsc", 1, Edx, 4, Some(pf::RDTSC), &["game_forms"]),
    f(
        "cx8",
        1,
        Edx,
        8,
        Some(pf::COMPARE_EXCHANGE_DOUBLE),
        &["conformance", "exec_fuzz"],
    ),
    f("cmov", 1, Edx, 15, None, &["conformance", "random"]),
    f("clfsh", 1, Edx, 19, None, &["unit:cpuid_reports_clflush_and_it_executes"]),
    f("mmx", 1, Edx, 23, Some(pf::MMX), &["mmx"]),
    f("fxsr", 1, Edx, 24, None, &["btcpu", "mmx"]),
    f("sse", 1, Edx, 25, Some(pf::XMMI), &["conformance", "random"]),
    f("sse2", 1, Edx, 26, Some(pf::XMMI64), &["conformance", "random"]),
    // leaf 1 ECX
    f("sse3", 1, Ecx, 0, Some(pf::SSE3), &["conformance", "sse3_align"]),
    f("pclmulqdq", 1, Ecx, 1, None, &["pclmulqdq"]),
    f("ssse3", 1, Ecx, 9, Some(pf::SSSE3), &["conformance", "avx"]),
    f("fma", 1, Ecx, 12, None, &["avx", "mxcsr_ctl"]),
    f(
        "cx16",
        1,
        Ecx,
        13,
        Some(pf::COMPARE_EXCHANGE128),
        &["conformance", "exec_fuzz"],
    ),
    f("sse4.1", 1, Ecx, 19, Some(pf::SSE4_1), &["sse41_blendv", "avx"]),
    f("sse4.2", 1, Ecx, 20, Some(pf::SSE4_2), &["pcmpistri", "avx"]),
    f("movbe", 1, Ecx, 22, None, &["avx", "exec_fuzz"]),
    f("popcnt", 1, Ecx, 23, None, &["conformance", "exec_fuzz"]),
    f("aes", 1, Ecx, 25, None, &["aes"]),
    f("xsave", 1, Ecx, 26, Some(pf::XSAVE_ENABLED), &["avx", "btcpu"]),
    f("osxsave", 1, Ecx, 27, None, &["avx"]),
    f("avx", 1, Ecx, 28, Some(pf::AVX), &["avx", "ycache"]),
    f("f16c", 1, Ecx, 29, None, &["avx", "game_forms"]),
    f("rdrand", 1, Ecx, 30, Some(pf::RDRAND), &["rdrand"]),
    // leaf 7.0 EBX/ECX/EDX
    f("bmi1", 7, Ebx, 3, None, &["avx", "conformance"]),
    f("avx2", 7, Ebx, 5, Some(pf::AVX2), &["avx", "ycache"]),
    f("bmi2", 7, Ebx, 8, None, &["avx", "exec_fuzz"]),
    f("erms", 7, Ebx, 9, Some(pf::ERMS), &["smc_rep_writes", "conformance"]),
    f("rdseed", 7, Ebx, 18, None, &["rdrand"]),
    f("adx", 7, Ebx, 19, None, &["adx"]),
    f("clflushopt", 7, Ebx, 23, None, &["cpuid_policy"]),
    f("vaes", 7, Ecx, 9, None, &["aes"]),
    f("vpclmulqdq", 7, Ecx, 10, None, &["pclmulqdq"]),
    f("fsrm", 7, Edx, 4, None, &["smc_rep_writes", "conformance"]),
    // 0x80000001 ECX/EDX
    f("lahf64", 0x8000_0001, Ecx, 0, None, &["conformance", "random"]),
    f("abm", 0x8000_0001, Ecx, 5, None, &["conformance", "avx"]),
    f("prefetchw", 0x8000_0001, Ecx, 8, None, &["cpuid_policy"]),
    f("syscall", 0x8000_0001, Edx, 11, None, &["unit:cpuid_profiles_are_coherent"]),
    f("nx", 0x8000_0001, Edx, 20, Some(pf::NX), &["smc_self_patch"]),
    f("rdtscp", 0x8000_0001, Edx, 27, Some(pf::RDTSCP), &["rdtscp"]),
    f("lm", 0x8000_0001, Edx, 29, None, &["conformance"]),
    // 0x80000007 EDX: invariant TSC (the counter runs at a constant rate in every state)
    f("invtsc", 0x8000_0007, Edx, 8, None, &["rdtscp"]),
];

/// A named CPU model the emulator can present.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    /// The default: today's CPUID, byte for byte, plus the extended leaves to 0x80000008 that
    /// every profile but [`Profile::Legacy`] reports.
    Current,
    /// `VMMATE_X86_AVX=0`: [`Profile::Current`] with the AVX family hidden (max basic leaf 7,
    /// no FMA/XSAVE/OSXSAVE/AVX/F16C, leaves 7, 0xB and 0xD zero). PF_* follow CPUID: no
    /// XSAVE_ENABLED/AVX/AVX2, since XGETBV and XSAVE #UD without OSXSAVE (before x86-avx2 the
    /// switch left PF_* at [`Profile::Current`]'s, which promised an XGETBV that faults).
    CurrentNoAvx,
    /// `VMMATE_X86_AVX=legacy`: CPUID as before emu-avx (max leaf 1).
    Legacy,
    /// No AVX family anywhere (CPUID, PF_*, XSTATE): SSE4.2 + POPCNT + PCLMULQDQ.
    Sse42,
    /// AVX, FMA, F16C, no AVX2/BMI.
    Avx,
    /// The proposed default after the block's A/B: an Alder Lake P-core signature (06_97H, the
    /// first Intel client part with VAES/VPCLMULQDQ and no AVX-512), AVX2, BMI,
    /// ADX, AES, PCLMULQDQ, VAES, VPCLMULQDQ, RDRAND, RDSEED, RDTSCP, ERMS, FSRM, a brand
    /// string and the extended leaves; no AVX-512, SHA, TSX or hybrid bits.
    Avx2,
    /// [`Profile::Avx2`] without AES/VAES/PCLMULQDQ/VPCLMULQDQ/RDRAND/RDSEED (triage).
    Avx2NoCrypto,
}

/// The profiles' names as `VMMATE_X86_CPUID` takes them.
pub const PROFILES: &[(&str, Profile)] = &[
    ("current", Profile::Current),
    ("current-noavx", Profile::CurrentNoAvx),
    ("legacy", Profile::Legacy),
    ("sse42", Profile::Sse42),
    ("avx", Profile::Avx),
    ("avx2", Profile::Avx2),
    ("avx2-nocrypto", Profile::Avx2NoCrypto),
];

const BASE_EDX: &[&str] = &[
    "fpu", "tsc", "cx8", "cmov", "clfsh", "mmx", "fxsr", "sse", "sse2",
];
const SSE42: &[&str] = &[
    "sse3",
    "pclmulqdq",
    "ssse3",
    "cx16",
    "sse4.1",
    "sse4.2",
    "movbe",
    "popcnt",
];
const AVX1: &[&str] = &["fma", "xsave", "osxsave", "avx", "f16c"];
const AVX2_BMI: &[&str] = &["bmi1", "avx2", "bmi2"];
const EXT_BASE: &[&str] = &["lahf64", "abm", "syscall", "nx", "lm"];
const CRYPTO: &[&str] = &["aes", "vaes", "vpclmulqdq", "rdrand", "rdseed"];
const AVX2_NEW: &[&str] = &[
    "erms",
    "adx",
    "clflushopt",
    "fsrm",
    "prefetchw",
    "rdtscp",
    "invtsc",
];

impl Profile {
    pub fn name(self) -> &'static str {
        PROFILES.iter().find(|p| p.1 == self).map_or("?", |p| p.0)
    }

    pub fn from_name(s: &str) -> Option<Profile> {
        PROFILES.iter().find(|p| p.0 == s).map(|p| p.1)
    }

    /// The feature names this profile reports (HTT is added at run time when the host has
    /// more than one CPU).
    pub fn features(self) -> Vec<&'static str> {
        let mut v: Vec<&'static str> = Vec::new();
        let mut add = |s: &[&'static str]| v.extend_from_slice(s);
        match self {
            Profile::Legacy => {
                add(&["fpu", "tsc", "cx8", "cmov", "mmx", "fxsr", "sse", "sse2"]);
                add(&["sse3", "ssse3", "cx16", "popcnt"]);
            }
            Profile::Current => {
                add(BASE_EDX);
                add(SSE42);
                add(AVX1);
                add(AVX2_BMI);
                add(EXT_BASE);
            }
            Profile::CurrentNoAvx | Profile::Sse42 => {
                add(BASE_EDX);
                add(SSE42);
                add(EXT_BASE);
            }
            Profile::Avx => {
                add(BASE_EDX);
                add(SSE42);
                add(AVX1);
                add(EXT_BASE);
            }
            Profile::Avx2 | Profile::Avx2NoCrypto => {
                add(BASE_EDX);
                add(SSE42);
                add(AVX1);
                add(AVX2_BMI);
                add(EXT_BASE);
                add(AVX2_NEW);
                if self == Profile::Avx2 {
                    add(CRYPTO);
                } else {
                    v.retain(|n| *n != "pclmulqdq");
                }
            }
        }
        v
    }

    /// Whether the profile reports the AVX state (XCR0 bit 2) to the OS view.
    pub fn has_avx(self) -> bool {
        self.features().contains(&"avx")
    }
}

/// The leaf words of one profile, computed once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub profile: Profile,
    /// Leaf 1 EAX: family/model/stepping.
    pub signature: u32,
    pub max_basic: u32,
    pub max_ext: u32,
    pub l1_ecx: u32,
    pub l1_edx: u32,
    pub l7_ebx: u32,
    pub l7_ecx: u32,
    pub l7_edx: u32,
    pub e1_ecx: u32,
    pub e1_edx: u32,
    pub e7_edx: u32,
    /// Leaves 0xB (x2APIC topology) and 0xD (XSAVE) are reported.
    pub topology: bool,
    pub xsave: bool,
    /// Leaf 0x15 (TSC/crystal ratio), 0x80000002-4 (brand), 0x80000006 (L2), 0x80000008
    /// (address sizes).
    pub extended_info: bool,
    /// Every leaf but 0 and 1 is zero, and no out-of-range rule (pre-emu-avx).
    pub legacy: bool,
    /// PF_* bits (64-bit processes; [`pf_mask`] drops what i386 code lacks).
    pub pf: u64,
    /// `VMMATE_CPU_TOPO=1` on a hybrid host: the hybrid bit, leaf 0x1A and per-core caches
    /// in leaves 4 and 0x80000006, from the table ntdll reports to GLPI ([`Table::with_hybrid`]).
    pub hybrid: Option<Hybrid>,
}

impl Table {
    pub fn new(p: Profile) -> Table {
        let names = p.features();
        let mut t = Table {
            profile: p,
            signature: 0x0006_06a0,
            max_basic: 0,
            max_ext: 0x8000_0001,
            l1_ecx: 0,
            l1_edx: 0,
            l7_ebx: 0,
            l7_ecx: 0,
            l7_edx: 0,
            e1_ecx: 0,
            e1_edx: 0,
            e7_edx: 0,
            topology: false,
            xsave: false,
            extended_info: false,
            legacy: p == Profile::Legacy,
            pf: 0,
            hybrid: None,
        };
        for n in &names {
            t.report(n);
        }
        let avx = names.contains(&"avx");
        match p {
            Profile::Legacy => t.max_basic = 1,
            Profile::Current | Profile::Avx => {
                t.max_basic = 0xd;
                t.topology = true;
                t.xsave = true;
            }
            Profile::CurrentNoAvx | Profile::Sse42 => t.max_basic = 7,
            Profile::Avx2 | Profile::Avx2NoCrypto => {
                // Alder Lake (family 6, model 0x97, stepping 2): AVX2/FMA/BMI/ADX/AES/PCLMUL/
                // VAES/VPCLMULQDQ/RDRAND/RDSEED/ERMS/FSRM without AVX-512. Skylake (0x506E3)
                // has no VAES; Ice Lake (0x706E5) implies AVX-512. Its hybrid and SHA bits are
                // left out (one core type, no SHA here).
                t.signature = 0x0009_0672;
                t.max_basic = 0x15;
                t.max_ext = 0x8000_0008;
                t.topology = true;
                t.xsave = true;
                t.extended_info = true;
            }
        }
        // every x86-64 part reports the extended leaves up to 0x80000008; code that reads
        // 0x80000006's L2 line size without checking the max extended leaf divides by it,
        // and above the max it would get a basic leaf's ECX
        if !t.legacy {
            t.max_ext = t.max_ext.max(0x8000_0008);
            t.extended_info = true;
        }
        debug_assert_eq!(avx, t.l1_ecx & (1 << 28) != 0);
        t
    }

    /// Sets feature `n`'s CPUID bit and its PF_* bit, if any.
    fn report(&mut self, n: &str) {
        let Some(ft) = FEATURES.iter().find(|ft| ft.name == n) else {
            panic!("profile {:?}: unknown feature {n}", self.profile);
        };
        let w = match (ft.leaf, ft.reg) {
            (1, Reg::Ecx) => &mut self.l1_ecx,
            (1, Reg::Edx) => &mut self.l1_edx,
            (7, Reg::Ebx) => &mut self.l7_ebx,
            (7, Reg::Ecx) => &mut self.l7_ecx,
            (7, Reg::Edx) => &mut self.l7_edx,
            (0x8000_0001, Reg::Ecx) => &mut self.e1_ecx,
            (0x8000_0001, Reg::Edx) => &mut self.e1_edx,
            (0x8000_0007, Reg::Edx) => &mut self.e7_edx,
            _ => panic!("feature {n}: no word for leaf {:#x} {:?}", ft.leaf, ft.reg),
        };
        *w |= 1 << ft.bit;
        if let Some(b) = ft.pf {
            self.pf |= 1 << b;
        }
    }

    /// `VMMATE_X86_CRYPTO` ([`crypto_switch`], on unless `=0`): the `current` profile also reports the
    /// crypto group (`All`: AES, VAES, VPCLMULQDQ, RDRAND with PF_RDRAND_INSTRUCTION_AVAILABLE,
    /// RDSEED, as [`Profile::Avx2`] does; PCLMULQDQ is reported already) or AES alone (`Aes`).
    /// `Off` and every other profile: the table unchanged.
    pub fn with_crypto(mut self, c: Crypto) -> Table {
        if self.profile != Profile::Current {
            return self;
        }
        let names: &[&str] = match c {
            Crypto::Off => &[],
            Crypto::Aes => &["aes"],
            Crypto::All => CRYPTO,
        };
        for n in names {
            self.report(n);
        }
        self
    }

    /// [`Table::new`] with the host's P/E topology (MC1, `VMMATE_CPU_TOPO=1`): CPUID.07H:EDX[15] (hybrid),
    /// the max basic leaf raised to 0x1A, leaf 0x1A's core type of the executing CPU (Core for the
    /// fastest `EfficiencyClass`, Atom for the others), and leaves 4 / 0x80000006 with that CPU's L1
    /// and L2 sizes, its cluster's sharing count and the host's line (0x80000006, which every
    /// profile but `legacy` reports). Only profiles that report the topology leaves take it
    /// (`legacy` and `current-noavx` stay as they are).
    pub fn with_hybrid(p: Profile, h: Option<Hybrid>) -> Table {
        let mut t = Table::new(p);
        if let Some(h) = h
            && t.topology
            && !t.legacy
        {
            t.hybrid = Some(h);
            t.max_basic = t.max_basic.max(x86::MAX_BASIC_HYBRID);
            t.l7_edx |= x86::LEAF7_EDX_HYBRID;
        }
        t
    }

    /// CPUID `leaf`.`sub` as executed on host CPU `cpu`: (EAX, EBX, ECX, EDX).
    pub fn query(&self, leaf: u32, sub: u32, cpu: u32) -> [u32; 4] {
        let leaf = if !self.legacy
            && ((leaf > self.max_basic && leaf < 0x8000_0000) || leaf > self.max_ext)
        {
            // Intel: above the max basic (or max extended) leaf, the highest basic leaf's data,
            // not zeros (code that skips the max-leaf check divides by what comes back)
            self.max_basic
        } else {
            leaf
        };
        match leaf {
            0 => [self.max_basic, 0x756e_6547, 0x6c65_746e, 0x4965_6e69],
            1 if self.legacy => [self.signature, 0, self.l1_ecx, self.l1_edx],
            _ if self.legacy => [0; 4],
            // EBX: CLFLUSH line size in quadwords, always 64 bytes as on every x86 part, even
            // when leaf 4 reports the host's 128-byte line with the hybrid topology (HotSpot's
            // start-up guarantee in vm_version_x86.cpp rejects any other size: Java exited at
            // start with 128, JAVA-REGRESS), addressable IDs, the executing CPU's APIC ID; EDX
            // HTT when the package has more than one CPU
            1 => [
                self.signature,
                CLFLUSH_LINE_QWORDS << 8 | topo::id_span() << 16 | (cpu & 0xff) << 24,
                self.l1_ecx,
                self.l1_edx | if topo::logical() > 1 { 1 << 28 } else { 0 },
            ],
            // Cache and topology, one coherent picture of the host: N = the host's logical
            // CPUs, one thread per core, one package; every leaf reports the x2APIC / APIC ID
            // of the executing CPU. Leaf 2: descriptor 0xff = "see leaf 4". Leaf 4 (Rosetta 2's
            // caches, probe 2026-11-02): 32 KiB 8-way L1d and L1i per core, an 8 MiB 16-way L2
            // shared by 4 (an Apple cluster), 64-byte lines. Leaf 0xB: SMT level 1 thread,
            // core level N (Wicked Engine divides by its SMT count on GenuineIntel).
            2 => [0x00ff_ff01, 0x00ff_ffff, 0x00ff_ffff, 0x00ff_ffff],
            4 => {
                if let Some(h) = &self.hybrid {
                    return h.leaf_4(cpu, sub, topo::id_span() - 1);
                }
                let cores = (topo::id_span() - 1) << 26;
                match sub {
                    0 => [cores | 0x121, 0x01c0_003f, 0x0000_00ff, 1],
                    1 => [cores | 0x122, 0x01c0_003f, 0x0000_00ff, 1],
                    2 => [cores | 0x0000_c143, 0x03c0_003f, 0x0000_1fff, 1],
                    _ => [0; 4],
                }
            }
            7 if sub == 0 => [0, self.l7_ebx, self.l7_ecx, self.l7_edx],
            0xb if self.topology => match sub {
                0 => [0, 1, 1 << 8, cpu],
                1 => [topo::id_bits(), topo::logical(), (2 << 8) | 1, cpu],
                _ => [0, 0, sub & 0xff, cpu],
            },
            // XSAVE: x87, SSE and AVX state, 832 bytes; XSAVEOPT; the AVX component (256 bytes
            // at 576). XSAVEC executes but is not reported (EAX bit 1): Windows uses the
            // compacted XSTATE layout in contexts exactly when the CPU has XSAVEC, and the OS
            // side here never compacts (ntdll:exception's CompactionMask checks)
            0xd if self.xsave => match sub {
                0 => [XCR0 as u32, XSAVE_SIZE, XSAVE_SIZE, 0],
                1 => [1, XSAVE_SIZE, 0, 0],
                2 => [256, XSAVE_AVX as u32, 0, 0],
                _ => [0; 4],
            },
            // TSC / core crystal clock: RDTSC counts the host's virtual counter (CNTFRQ),
            // shifted left by tsc_shift() when TSC-PAUSE scales it, so the crystal is CNTFRQ
            // and the ratio 2^shift: 1. (QueryPerformanceFrequency is another rate, 10 MHz:
            // vmmate-nt sys/time.rs.)
            0x15 if self.extended_info => [1, 1 << tsc_shift(), counter_hz(), 0],
            0x1a => match &self.hybrid {
                Some(h) => h.leaf_1a(cpu),
                None => [0; 4],
            },
            0x8000_0000 => [self.max_ext, 0, 0, 0],
            0x8000_0001 => [0, 0, self.e1_ecx, self.e1_edx],
            0x8000_0002..=0x8000_0004 if self.extended_info => {
                let b = brand();
                let k = (leaf - 0x8000_0002) as usize * 16;
                let w = |i: usize| u32::from_le_bytes(b[k + i..k + i + 4].try_into().unwrap());
                [w(0), w(4), w(8), w(12)]
            }
            // L2 (as leaf 4.2): 8 MiB, 16-way (encoding 8), 64-byte lines
            0x8000_0006 if self.extended_info => match &self.hybrid {
                Some(h) => [0, 0, h.ext_l2_ecx(cpu), 0],
                None => [0, 0, 0x2000_8040, 0],
            },
            0x8000_0007 => [0, 0, 0, self.e7_edx],
            // 39 physical, 48 linear address bits
            0x8000_0008 if self.extended_info => [0x3027, 0, 0, 0],
            _ => [0; 4],
        }
    }
}

/// CPUID leaf 1 EBX bits 15:8: the CLFLUSH line size in quadwords (8: 64 bytes), with or without
/// the hybrid topology: Java HotSpot refuses to start on any other size.
pub const CLFLUSH_LINE_QWORDS: u32 = 8;
/// CPUID leaf 1 EDX bit 19: CLFLUSH is supported.
pub const CPUID1_EDX_CLFSH: u32 = 1 << 19;
use crate::interp::sse4::{XCR0, XSAVE_AVX, XSAVE_SIZE};

/// TSC-PAUSE: RDTSC's left shift (0: the raw counter). Set once by [`set_tsc_scale`] before
/// the guest runs.
static TSC_SHIFT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The smallest shift that takes a counter of `hz` to at least 1 GHz (FEX's SmallTSCScale
/// rule: 6 on Apple silicon's 24 MHz, 0 on an ARMv9.1 1 GHz counter).
pub fn tsc_shift_for(hz: u64) -> u32 {
    let mut k = 0;
    while hz != 0 && k < 16 && hz << k < 1_000_000_000 {
        k += 1;
    }
    k
}

/// RDTSC's left shift now (0 unless [`set_tsc_scale`] turned scaling on).
pub fn tsc_shift() -> u32 {
    TSC_SHIFT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Scale RDTSC to at least 1 GHz (`on`) or not (xtajit, from `VMMATE_X86_TSC_SCALE`), and
/// return the shift, which the JIT's `Config::tsc_shift` takes.
pub fn set_tsc_scale(on: bool) -> u8 {
    let k = if on {
        tsc_shift_for(counter_hz() as u64)
    } else {
        0
    };
    TSC_SHIFT.store(k, std::sync::atomic::Ordering::Relaxed);
    k as u8
}

/// The host's counter frequency (CNTFRQ_EL0, read, never assumed: 24 MHz on M1 and M2; a
/// process built with a newer SDK on M3 and later may see a 1 GHz counter instead).
pub fn counter_hz() -> u32 {
    #[cfg(target_arch = "aarch64")]
    {
        let v: u64;
        // SAFETY: reading the counter frequency register (EL0 access enabled on macOS).
        unsafe { std::arch::asm!("mrs {v}, cntfrq_el0", v = out(reg) v, options(nomem, nostack)) };
        if v != 0 {
            return u32::try_from(v).unwrap_or(24_000_000);
        }
    }
    24_000_000
}

/// The brand string (leaves 0x80000002-4, 48 bytes with the NUL): the host chip's name, honest
/// and parseable, e.g. "Apple M2 (vmmate x86-64)".
pub fn brand() -> &'static [u8; 48] {
    static B: OnceLock<[u8; 48]> = OnceLock::new();
    B.get_or_init(|| {
        let chip = &vmmate_hostcaps::host().chip.brand;
        let chip = if chip.is_empty() {
            "Apple silicon"
        } else {
            chip
        };
        brand_bytes(&format!("{chip} (vmmate x86-64)"))
    })
}

/// `s` as a NUL-padded 48-byte brand (ASCII only, at most 47 characters).
pub fn brand_bytes(s: &str) -> [u8; 48] {
    let mut b = [0u8; 48];
    for (k, ch) in s
        .bytes()
        .filter(|c| (0x20..0x7f).contains(c))
        .take(47)
        .enumerate()
    {
        b[k] = ch;
    }
    b
}

/// CPUID's topology: the host's logical CPUs as one package of single-thread cores.
pub mod topo {
    /// Logical CPUs (the host's, 1..=64: leaf 4 EAX[31:26] holds the addressable core IDs
    /// - 1 in 6 bits, so the span must stay <= 64).
    pub fn logical() -> u32 {
        static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            std::thread::available_parallelism()
                .map_or(1, |n| u32::try_from(n.get()).unwrap_or(64).clamp(1, 64))
        })
    }
    /// Bits of the x2APIC ID that number the package's CPUs (leaf 0xB's core-level shift).
    pub fn id_bits() -> u32 {
        32 - (logical() - 1).leading_zeros()
    }
    /// Addressable IDs in the package: the power of two covering `logical` (leaf 1
    /// EBX[23:16], leaf 4 EAX[31:26] + 1).
    pub fn id_span() -> u32 {
        1 << id_bits()
    }
    /// The x2APIC ID of the CPU running the caller, below `logical`: the Windows logical processor
    /// ntdll reports (vmmate-nt's `vmm_cpu_current` in ntdll.so, looked up at run time: the
    /// fastest level first on hybrid hosts), else the host CPU number (macOS's
    /// `pthread_cpu_number_np`). RDTSCP's TSC_AUX is the same number.
    pub fn current_cpu() -> u32 {
        static CUR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let f = *CUR.get_or_init(|| crate::jit::smc::ntdll_sym(c"vmm_cpu_current") as usize);
        if f != 0 {
            // SAFETY: vmmate-nt's `uint32_t vmm_cpu_current(void)` (cpus.rs, vmmate_nt.h).
            let f: unsafe extern "C" fn() -> u32 = unsafe { std::mem::transmute(f) };
            // SAFETY: no arguments, no preconditions.
            return unsafe { f() } % logical();
        }
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn pthread_cpu_number_np(cpu: *mut usize) -> i32;
            }
            let mut n = 0usize;
            // SAFETY: writes one usize through a valid pointer (macOS 11+).
            if unsafe { pthread_cpu_number_np(&mut n) } == 0 {
                return u32::try_from(n).unwrap_or(0) % logical();
            }
        }
        0
    }
}

/// The process's profile: `VMMATE_X86_CPUID`, else the older `VMMATE_X86_AVX` switch, else
/// [`Profile::Current`]. An unknown name keeps the default (and says so once).
pub fn profile() -> Profile {
    static P: OnceLock<Profile> = OnceLock::new();
    *P.get_or_init(|| {
        let p = profile_from(
            std::env::var("VMMATE_X86_CPUID").ok().as_deref(),
            std::env::var("VMMATE_X86_AVX").ok().as_deref(),
        );
        if std::env::var_os("VMMATE_X86_CPUID").is_some() || trace_on() {
            eprintln!("vmmate-x86: cpuid profile {}", p.name());
        }
        p
    })
}

/// [`profile`]'s rule over the two variables' values.
pub fn profile_from(cpuid: Option<&str>, avx: Option<&str>) -> Profile {
    if let Some(s) = cpuid {
        match Profile::from_name(s) {
            Some(p) => return p,
            None => eprintln!("vmmate-x86: unknown VMMATE_X86_CPUID={s}, using current"),
        }
    }
    match avx {
        Some("legacy") => Profile::Legacy,
        Some("0") => Profile::CurrentNoAvx,
        _ => Profile::Current,
    }
}

/// The process's table.
pub fn table() -> &'static Table {
    static T: OnceLock<Table> = OnceLock::new();
    T.get_or_init(|| Table::with_hybrid(profile(), host_hybrid()).with_crypto(crypto_switch()))
}

/// What `VMMATE_X86_CRYPTO` adds to the `current` profile's CPUID (x86-emulator.md 10.53,
/// on by default since 10.55).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crypto {
    /// `0` (the kill switch), or a host without FEAT_AES and FEAT_PMULL: the table before
    /// the switch.
    Off,
    /// `aes`: CPUID.01H:ECX[25] alone.
    Aes,
    /// Unset (the default), `1` or any other value (named once on stderr): AES, VAES,
    /// VPCLMULQDQ, RDRAND, RDSEED.
    All,
}

/// `VMMATE_X86_CRYPTO`'s rule over its value and the host: the group is reported only when
/// the host has FEAT_AES and FEAT_PMULL (the translator lowers AES-NI and (V)PCLMULQDQ to them);
/// without them it is off, and an explicit value says so once.
pub fn crypto_from(v: Option<&str>, host: bool) -> Crypto {
    let c = match v {
        Some("0") => return Crypto::Off,
        Some("aes") => Crypto::Aes,
        None | Some("1") => Crypto::All,
        Some(other) => {
            eprintln!(
                "vmmate-x86: VMMATE_X86_CRYPTO={other:?} not recognised: on (only 0 turns it off)"
            );
            Crypto::All
        }
    };
    if !host {
        if v.is_some() {
            eprintln!(
                "vmmate-x86: VMMATE_X86_CRYPTO ignored: this CPU lacks FEAT_AES or FEAT_PMULL"
            );
        }
        return Crypto::Off;
    }
    c
}

fn crypto_switch() -> Crypto {
    crypto_from(
        std::env::var("VMMATE_X86_CRYPTO").ok().as_deref(),
        crate::jit::has_aes() && crate::jit::has_pmull(),
    )
}

/// `VMMATE_CPU_TOPO` as vmmate-nt reads it: on when unset (the all-on build),
/// `1` or `trace`; `0` (the kill switch) and every other value off.
fn topo_switch(v: Option<&str>) -> bool {
    v.is_none_or(|v| matches!(v.trim(), "1" | "trace"))
}

/// `VMMATE_CPU_TOPO` on ([`topo_switch`]) and ntdll reports a hybrid topology: the table GLPI and
/// the
/// CPU sets are built from, read through vmmate-nt's `vmm_cpu_topology` export in ntdll.so (looked
/// up at run time, as the emulator's other Wine hooks: no link to the LGPL side), so CPUID agrees with
/// `GetLogicalProcessorInformationEx` CPU for CPU. `None` (CPUID unchanged) when the switch is off,
/// ntdll's switch is off (it then writes nothing) or the host is not hybrid.
fn host_hybrid() -> Option<Hybrid> {
    let v = std::env::var("VMMATE_CPU_TOPO");
    if !topo_switch(v.ok().as_deref()) {
        return None;
    }
    type Topo = unsafe extern "C" fn(*mut VmmCpu, u32) -> u32;
    let mut cpus = [VmmCpu::default(); vmmate_cputopo::MAX_CPUS];
    let f = crate::jit::smc::ntdll_sym(c"vmm_cpu_topology");
    // SAFETY: a C symbol of ntdll.so whose signature vmmate-nt exports (cpus.rs vmm_cpu_topology,
    // engine/nt/vmmate_nt.h); it writes at most `max` entries into the buffer.
    let n = unsafe {
        if f.is_null() {
            return None;
        }
        let f: Topo = std::mem::transmute(f);
        f(cpus.as_mut_ptr(), cpus.len() as u32) as usize
    };
    let h = Hybrid::new(
        &cpus[..n.min(cpus.len())],
        vmmate_hostcaps::host().cache_line,
    );
    if trace_on() {
        eprintln!(
            "vmmate-x86: cpuid hybrid topology: {}",
            h.map_or_else(|| "none".to_string(), |h| format!("{} cpus", h.len()))
        );
    }
    h
}

/// PF_* bits for `IsProcessorFeaturePresent` (bit n = PF n). i386 code has no CMPXCHG16B.
pub fn pf_mask(t: &Table, bits32: bool) -> u64 {
    if bits32 {
        t.pf & !(1 << pf::COMPARE_EXCHANGE128)
    } else {
        t.pf
    }
}

/// The XSTATE features (XCR0 bits) the OS view may report for this profile: x87|SSE, plus AVX
/// when the profile has it.
pub fn xstate_features(t: &Table) -> u64 {
    if t.l1_ecx & (1 << 28) != 0 { XCR0 } else { 3 }
}

/// `VMMATE_X86_CPUID_TRACE` is set.
pub fn trace_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VMMATE_X86_CPUID_TRACE").is_some_and(|v| v != "0"))
}

/// Seen (leaf, subleaf) pairs: a bit per pair for leaves 0..0x40 and 0x80000000..0x40 with
/// subleaves 0..16 (other pairs are logged up to [`TRACE_OTHER_MAX`] times).
static SEEN: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static OTHER: AtomicUsize = AtomicUsize::new(0);
const TRACE_OTHER_MAX: usize = 64;
static PF_SEEN: AtomicU64 = AtomicU64::new(0);
static XGETBV_SEEN: AtomicU64 = AtomicU64::new(0);

/// First sighting of `key` in the bit set (0..2048).
fn first(key: usize) -> bool {
    let w = &SEEN[key / 64];
    let m = 1u64 << (key % 64);
    w.fetch_or(m, Ordering::Relaxed) & m == 0
}

/// Log a CPUID query (once per distinct leaf/subleaf).
pub fn trace_cpuid(leaf: u32, sub: u32, out: [u32; 4], rip: u64) {
    let key = match leaf {
        0..0x40 => Some(leaf as usize),
        0x8000_0000..0x8000_0040 => Some(0x40 + (leaf - 0x8000_0000) as usize),
        _ => None,
    };
    let new = match key {
        Some(k) if sub < 16 => first(k * 16 + sub as usize),
        _ => OTHER.fetch_add(1, Ordering::Relaxed) < TRACE_OTHER_MAX,
    };
    if new {
        eprintln!(
            "vmmate-x86: cpuid-trace cpuid {leaf:#x}.{sub} -> {:08x} {:08x} {:08x} {:08x} at {rip:#x} ({})",
            out[0],
            out[1],
            out[2],
            out[3],
            table().profile.name()
        );
    }
}

/// Log an XGETBV (once per XCR index below 64).
pub fn trace_xgetbv(xcr: u32, rip: u64) {
    if xcr < 64 && XGETBV_SEEN.fetch_or(1 << xcr, Ordering::Relaxed) & (1 << xcr) == 0 {
        eprintln!("vmmate-x86: cpuid-trace xgetbv {xcr} at {rip:#x}");
    }
}

/// Log an IsProcessorFeaturePresent query from a PE side (once per feature below 64).
pub fn trace_pf(feature: u32, present: bool) {
    let new =
        feature >= 64 || PF_SEEN.fetch_or(1 << feature, Ordering::Relaxed) & (1 << feature) == 0;
    if new {
        eprintln!("vmmate-x86: cpuid-trace IsProcessorFeaturePresent({feature}) = {present}");
    }
}

/// CPUID on the guest state: EAX = leaf, ECX = subleaf in; EAX, EBX, ECX, EDX out.
pub fn cpuid(c: &mut crate::CpuState) {
    let leaf = c.gpr[0] as u32;
    let sub = c.gpr[1] as u32;
    let r = table().query(leaf, sub, topo::current_cpu());
    if trace_on() {
        trace_cpuid(leaf, sub, r, c.rip);
    }
    c.gpr[0] = r[0] as u64;
    c.gpr[3] = r[1] as u64;
    c.gpr[1] = r[2] as u64;
    c.gpr[2] = r[3] as u64;
}

#[cfg(test)]
mod tests {
    #[test]
    fn tsc_scale_reaches_a_gigahertz_like_fex() {
        use super::tsc_shift_for;
        assert_eq!(tsc_shift_for(24_000_000), 6);
        assert_eq!(tsc_shift_for(19_200_000), 6);
        assert_eq!(tsc_shift_for(1_000_000_000), 0);
        assert_eq!(tsc_shift_for(0), 0);
        for hz in [1_000_000u64, 24_000_000, 62_500_000, 1_000_000_000] {
            let k = tsc_shift_for(hz);
            assert!(hz << k >= 1_000_000_000 && (k == 0 || hz << (k - 1) < 1_000_000_000));
        }
    }

    /// Leaf 0x15's rate (CNTFRQ * EBX / EAX) is the rate the scaled RDTSC counts at (within
    /// 1 %), and the scaled values never go backwards across threads.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn scaled_tsc_matches_leaf_15_and_is_monotonic() {
        let hz = super::counter_hz() as u64;
        let k = super::tsc_shift_for(hz);
        let leaf_rate = hz as f64 * (1u64 << k) as f64;
        let t0 = crate::interp::rdtsc() << k;
        let i0 = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let t1 = crate::interp::rdtsc() << k;
        let measured = (t1 - t0) as f64 / i0.elapsed().as_secs_f64();
        assert!(
            (measured / leaf_rate - 1.0).abs() < 0.01,
            "measured {measured} vs leaf 0x15 {leaf_rate}"
        );
        let last = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let ts: Vec<_> = (0..4)
            .map(|_| {
                let last = last.clone();
                std::thread::spawn(move || {
                    for _ in 0..20_000 {
                        let seen = last.load(std::sync::atomic::Ordering::Acquire);
                        let now = crate::interp::rdtsc() << k;
                        assert!(now >= seen, "{now} < {seen}");
                        last.fetch_max(now, std::sync::atomic::Ordering::AcqRel);
                    }
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
    }

    use super::*;

    #[test]
    fn cpu_topo_is_on_unless_off_as_vmmate_nt_reads_it() {
        assert!(topo_switch(None), "on since the all-on build");
        assert!(topo_switch(Some(" 1 ")) && topo_switch(Some("trace")));
        assert!(!topo_switch(Some("0")), "the kill switch");
        assert!(
            !topo_switch(Some("2")),
            "vmmate-nt's 0: pecores decides, no CPUID leaves"
        );
    }

    /// The CPUID code as it was before this table (main d1bac542 + store-tier 8d0d4ae1's
    /// PCLMULQDQ bit), frozen: `avx` false is `VMMATE_X86_AVX=0`, `legacy` true is
    /// `VMMATE_X86_AVX=legacy`.
    fn frozen(leaf: u32, sub: u32, cpu: u32, avx: bool, legacy: bool) -> [u32; 4] {
        const MAX_EXTENDED_LEAF: u32 = 0x8000_0001;
        let max_basic = if avx { 0xd } else { 7 };
        let leaf =
            if !legacy && ((leaf > max_basic && leaf < 0x8000_0000) || leaf > MAX_EXTENDED_LEAF) {
                max_basic
            } else {
                leaf
            };
        let (a, b, cx, d) = match leaf {
            0 if legacy => (1, 0x756e_6547, 0x6c65_746e, 0x4965_6e69),
            1 if legacy => (
                0x0006_06a0,
                0,
                1 | (1 << 9) | (1 << 13) | (1 << 23),
                1 | (1 << 4) | (1 << 8) | (1 << 15) | (1 << 23) | (1 << 24) | (1 << 25) | (1 << 26),
            ),
            _ if legacy => (0, 0, 0, 0),
            0 => (
                if avx { 0xd } else { 7 },
                0x756e_6547,
                0x6c65_746e,
                0x4965_6e69,
            ),
            1 => (
                0x0006_06a0,
                CLFLUSH_LINE_QWORDS << 8 | topo::id_span() << 16 | (cpu & 0xff) << 24,
                1 | (1 << 1)
                    | (1 << 9)
                    | (1 << 13)
                    | (1 << 19)
                    | (1 << 20)
                    | (1 << 22)
                    | (1 << 23)
                    | if avx {
                        (1 << 12) | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 29)
                    } else {
                        0
                    },
                1 | (1 << 4)
                    | (1 << 8)
                    | (1 << 15)
                    | CPUID1_EDX_CLFSH
                    | (1 << 23)
                    | if topo::logical() > 1 { 1 << 28 } else { 0 }
                    | (1 << 24)
                    | (1 << 25)
                    | (1 << 26),
            ),
            2 => (0x00ff_ff01, 0x00ff_ffff, 0x00ff_ffff, 0x00ff_ffff),
            4 => {
                let cores = (topo::id_span() - 1) << 26;
                match sub {
                    0 => (cores | 0x121, 0x01c0_003f, 0x0000_00ff, 1),
                    1 => (cores | 0x122, 0x01c0_003f, 0x0000_00ff, 1),
                    2 => (cores | 0x0000_c143, 0x03c0_003f, 0x0000_1fff, 1),
                    _ => (0, 0, 0, 0),
                }
            }
            0xb if avx => match sub {
                0 => (0, 1, 1 << 8, cpu),
                1 => (topo::id_bits(), topo::logical(), (2 << 8) | 1, cpu),
                _ => (0, 0, sub & 0xff, cpu),
            },
            7 if sub == 0 && avx => (0, (1 << 3) | (1 << 5) | (1 << 8), 0, 0),
            0xd if avx => match sub {
                0 => (XCR0 as u32, XSAVE_SIZE, XSAVE_SIZE, 0),
                1 => (1, XSAVE_SIZE, 0, 0),
                2 => (256, XSAVE_AVX as u32, 0, 0),
                _ => (0, 0, 0, 0),
            },
            0x8000_0000 => (MAX_EXTENDED_LEAF, 0, 0, 0),
            0x8000_0001 => (0, 0, 1 | (1 << 5), (1 << 11) | (1 << 20) | (1 << 29)),
            _ => (0, 0, 0, 0),
        };
        [a, b, cx, d]
    }

    fn leaves() -> impl Iterator<Item = u32> {
        (0..=0x20u32)
            .chain(0x4000_0000..=0x4000_0001)
            .chain(0x8000_0000..=0x8000_0020)
            .chain([0x7fff_ffff, 0xffff_ffff])
    }

    /// The default profile is today's CPUID byte for byte, as are the two old diagnostics
    /// (review F2): every leaf 0..0x20, the hypervisor range, 0x80000000..0x80000020, the
    /// subleaves 0..20, on two CPU numbers. The non-legacy profiles report the
    /// extended leaves 0x80000000 and 0x80000002-0x80000008 instead (checked by
    /// `the_l2_line_size_is_never_zero` and `extended_leaves_of_every_profile`).
    #[test]
    fn current_is_byte_identical() {
        for (p, avx, legacy) in [
            (Profile::Current, true, false),
            (Profile::CurrentNoAvx, false, false),
            (Profile::Legacy, false, true),
        ] {
            let t = Table::new(p);
            for leaf in leaves() {
                if !legacy && leaf != 0x8000_0001 && (0x8000_0000..=0x8000_0008).contains(&leaf) {
                    continue;
                }
                for sub in 0..20 {
                    for cpu in [0, topo::logical() - 1] {
                        assert_eq!(
                            t.query(leaf, sub, cpu),
                            frozen(leaf, sub, cpu, avx, legacy),
                            "{p:?} leaf {leaf:#x}.{sub} cpu {cpu}"
                        );
                    }
                }
            }
        }
    }

    /// PF_* of the default profile is the PE sides' old static list (xtajit64.c/wowcpu.c).
    #[test]
    fn current_pf_is_the_old_list() {
        let old64: u64 = [3, 6, 8, 10, 12, 2, 13, 36, 37, 38, 17, 39, 40, 14]
            .iter()
            .map(|b| 1u64 << b)
            .sum();
        let old32 = old64 & !(1 << 14);
        let t = Table::new(Profile::Current);
        assert_eq!(pf_mask(&t, false), old64);
        assert_eq!(pf_mask(&t, true), old32);
        assert_eq!(xstate_features(&Table::new(Profile::Current)), 7);
        // VMMATE_X86_AVX=0: the old list without what needs OSXSAVE (LOW-3)
        let noavx = old64 & !(1 << pf::XSAVE_ENABLED | 1 << pf::AVX | 1 << pf::AVX2);
        assert_eq!(pf_mask(&Table::new(Profile::CurrentNoAvx), false), noavx);
    }

    /// The selection rule: the new variable wins, the old one maps to its old behaviour.
    #[test]
    fn profile_selection() {
        assert_eq!(profile_from(None, None), Profile::Current);
        assert_eq!(profile_from(None, Some("0")), Profile::CurrentNoAvx);
        assert_eq!(profile_from(None, Some("legacy")), Profile::Legacy);
        assert_eq!(profile_from(None, Some("1")), Profile::Current);
        assert_eq!(profile_from(Some("avx2"), Some("0")), Profile::Avx2);
        assert_eq!(profile_from(Some("bogus"), None), Profile::Current);
        for (n, p) in PROFILES {
            assert_eq!(Profile::from_name(n), Some(*p));
            assert_eq!(p.name(), *n);
        }
    }

    /// Every profile is a coherent part: no feature without its prerequisites, the OS view
    /// agrees with CPUID, and nothing above the max leaves.
    #[test]
    fn cpuid_profiles_are_coherent() {
        for (_, p) in PROFILES {
            let t = Table::new(*p);
            let has = |n: &str| p.features().contains(&n);
            for (dep, on) in [
                ("avx2", "avx"),
                ("fma", "avx"),
                ("f16c", "avx"),
                ("avx", "osxsave"),
                ("osxsave", "xsave"),
                ("vaes", "aes"),
                ("vaes", "avx"),
                ("vpclmulqdq", "pclmulqdq"),
                ("vpclmulqdq", "avx"),
                ("sse4.2", "sse4.1"),
                ("sse4.1", "ssse3"),
                ("ssse3", "sse3"),
                ("fsrm", "erms"),
            ] {
                assert!(!has(dep) || has(on), "{p:?}: {dep} without {on}");
            }
            // long mode reports syscall in 64-bit code (the x64 syscall stubs run it)
            assert!(has("lm") == has("syscall"), "{p:?}");
            assert_eq!(t.pf >> pf::AVX & 1 != 0, has("avx"), "{p:?}");
            // the OS view promises XGETBV/XSAVE exactly when they run (LOW-3)
            let osx = crate::interp::sse4::profile_xcr0(&t);
            assert_eq!(t.pf >> pf::XSAVE_ENABLED & 1 != 0, osx.is_ok(), "{p:?}");
            assert_eq!(
                osx.unwrap_or(0),
                if has("osxsave") {
                    xstate_features(&t)
                } else {
                    0
                }
            );
            assert_eq!(xstate_features(&t) & 4 != 0, has("avx"), "{p:?}");
            if t.max_basic >= 0xd && has("xsave") {
                assert_eq!(t.query(0xd, 0, 0)[0] as u64, XCR0);
            }
            assert!(t.max_ext >= 0x8000_0001);
            // no AVX-512 / SHA / hybrid / hypervisor bits in any profile
            assert_eq!(
                t.l7_ebx & ((1 << 16) | (1 << 29) | (1 << 30) | (1 << 31)),
                0
            );
            assert_eq!(t.l7_edx & (1 << 15), 0, "hybrid");
            assert_eq!(t.query(1, 0, 0)[2] >> 31, 0, "hypervisor");
        }
    }

    /// MC1: with a hybrid table (an M2: E cores 0-3, P cores 4-7) the default profile says hybrid,
    /// answers leaf 0x1A per executing CPU and reports that CPU's caches; every other leaf is
    /// unchanged, and the legacy profiles never take it.
    #[test]
    fn hybrid_leaves_follow_the_table() {
        let mut cpus = [VmmCpu::default(); 8];
        for (i, c) in cpus.iter_mut().enumerate() {
            let p = i >= 4;
            *c = VmmCpu {
                efficiency_class: p as u8,
                level: !p as u8,
                cluster: p as u8,
                reserved: 0,
                l1i: if p { 192 << 10 } else { 128 << 10 },
                l1d: if p { 128 << 10 } else { 64 << 10 },
                l2: if p { 16 << 20 } else { 4 << 20 },
            };
        }
        let h = Hybrid::new(&cpus, 128);
        assert!(h.is_some());
        let base = Table::new(Profile::Current);
        let t = Table::with_hybrid(Profile::Current, h);
        assert_eq!(t.query(0, 0, 0)[0], 0x1a);
        assert_eq!(t.query(7, 0, 0)[3] & (1 << 15), 1 << 15, "hybrid");
        assert_eq!(t.query(0x1a, 0, 0)[0] >> 24, x86::CORE_TYPE_ATOM);
        assert_eq!(t.query(0x1a, 0, 5)[0] >> 24, x86::CORE_TYPE_CORE);
        // leaf 4 on a P core: its 16 MiB L2 shared by its 4-CPU cluster, 128-byte lines
        let l2 = t.query(4, 2, 5);
        assert_eq!((l2[0] >> 14 & 0xfff) + 1, 4);
        assert_eq!(
            ((l2[1] >> 22) + 1) * ((l2[1] & 0xfff) + 1) * (l2[2] + 1),
            16 << 20
        );
        assert_eq!(
            t.query(4, 2, 0)[2] + 1,
            (4 << 20) / (16 * 128),
            "E cluster L2"
        );
        assert_eq!(
            t.query(4, 0, 0)[0] >> 26,
            base.query(4, 0, 0)[0] >> 26,
            "core IDs field"
        );
        // the extended leaves of a hybrid part: max 0x80000008, the brand, the executing CPU's
        // L2 and the host's line in 0x80000006
        assert_eq!(t.query(0x8000_0000, 0, 0)[0], 0x8000_0008);
        assert_eq!(&t.query(0x8000_0002, 0, 0)[0].to_le_bytes(), &brand()[..4]);
        assert_eq!(
            t.query(0x8000_0006, 0, 5)[2],
            (16 << 10) << 16 | 0x8 << 12 | 128
        );
        assert_eq!(t.query(0x8000_0006, 0, 0)[2] >> 16, 4 << 10, "E cluster L2");
        // leaf 1's CLFLUSH line stays 64 bytes on every core though leaf 4 reports 128: HotSpot's
        // guarantee(clflush_size == 8) in vm_version_x86.cpp ends the JVM at start otherwise
        for cpu in 0..8 {
            assert_eq!(
                t.query(1, 0, cpu)[1] >> 8 & 0xff,
                CLFLUSH_LINE_QWORDS,
                "cpu {cpu}"
            );
        }
        // every other leaf is today's
        for leaf in [1u32, 2, 0xb, 0xd, 0x8000_0001] {
            for sub in 0..4 {
                assert_eq!(
                    t.query(leaf, sub, 3),
                    base.query(leaf, sub, 3),
                    "{leaf:#x}.{sub}"
                );
            }
        }
        assert_eq!(t.query(7, 0, 0)[..3], base.query(7, 0, 0)[..3]);
        // 0xe..0x19 now read zero (below the max), above 0x1A the max leaf's data (Intel's rule)
        assert_eq!(t.query(0x10, 0, 0), [0; 4]);
        assert_eq!(t.query(0x30, 0, 6), t.query(0x1a, 0, 6));
        // Avx2 reports the per-core L2 in 0x80000006 too
        let a = Table::with_hybrid(Profile::Avx2, h);
        assert_eq!(a.query(0x8000_0006, 0, 6)[2] >> 16, 16 << 10);
        assert_eq!(a.query(0x8000_0006, 0, 1)[2] >> 16, 4 << 10);
        // profiles without the topology leaves, and no table: unchanged
        for p in [Profile::Legacy, Profile::CurrentNoAvx] {
            assert_eq!(Table::with_hybrid(p, h), Table::new(p));
        }
        assert_eq!(Table::with_hybrid(Profile::Current, None), base);
    }

    /// The new profile's leaves: Alder Lake signature, brand string, TSC ratio,
    /// address sizes; leaf 0x40000000 follows the out-of-range rule (no hypervisor vendor).
    #[test]
    fn avx2_profile_leaves() {
        let t = Table::new(Profile::Avx2);
        assert_eq!(t.query(1, 0, 0)[0], 0x0009_0672);
        assert_eq!(t.query(0, 0, 0)[0], 0x15);
        assert_eq!(t.query(0x8000_0000, 0, 0)[0], 0x8000_0008);
        let mut b = Vec::new();
        for l in 0x8000_0002..=0x8000_0004 {
            for w in t.query(l, 0, 0) {
                b.extend_from_slice(&w.to_le_bytes());
            }
        }
        let s = std::str::from_utf8(&b).unwrap().trim_end_matches('\0');
        assert!(s.ends_with("(vmmate x86-64)"), "{s:?}");
        assert_eq!(b[47], 0);
        let tsc = t.query(0x15, 0, 0);
        assert_eq!((tsc[0], tsc[1]), (1, 1));
        assert_eq!(tsc[2], counter_hz());
        assert_eq!(t.query(0x8000_0008, 0, 0)[0] & 0xffff, 0x3027);
        assert_eq!(t.query(0x4000_0000, 0, 0), t.query(0x15, 0, 0));
        assert_eq!(t.query(0x8000_0007, 0, 0)[3], 1 << 8, "invariant TSC");
        // 7.0: BMI1 AVX2 BMI2 ERMS RDSEED ADX CLFLUSHOPT; VAES VPCLMULQDQ; FSRM
        assert_eq!(
            t.query(7, 0, 0)[1..],
            [
                (1 << 3) | (1 << 5) | (1 << 8) | (1 << 9) | (1 << 18) | (1 << 19) | (1 << 23),
                (1 << 9) | (1 << 10),
                1 << 4
            ]
        );
        let nc = Table::new(Profile::Avx2NoCrypto);
        assert_eq!(nc.l1_ecx & ((1 << 1) | (1 << 25) | (1 << 30)), 0);
        assert_eq!(nc.l7_ecx, 0);
        assert_eq!(brand_bytes(&"x".repeat(60))[47], 0);
    }

    /// A program may read CPUID.80000006H:ECX[7:0], the L2 line
    /// size, without checking the max extended leaf, and divide by it. Every profile reports
    /// 0x80000006 (max extended leaf 0x80000008) with a non-zero line, with and without the hybrid
    /// table (on an M2 the hybrid table made the leaf fall to 0x1A, whose ECX is 0; current-noavx
    /// and sse42 fell to leaf 7). `legacy` stays CPUID as before emu-avx (max leaf 1, every other
    /// leaf zero): the bisect baseline.
    #[test]
    fn the_l2_line_size_is_never_zero() {
        let mut cpus = [VmmCpu::default(); 8];
        for (i, c) in cpus.iter_mut().enumerate() {
            let p = i >= 4;
            *c = VmmCpu {
                efficiency_class: p as u8,
                level: !p as u8,
                cluster: p as u8,
                reserved: 0,
                l1i: 128 << 10,
                l1d: 64 << 10,
                l2: 4 << 20,
            };
        }
        let h = Hybrid::new(&cpus, 128);
        assert!(h.is_some());
        for &(name, p) in PROFILES {
            if p == Profile::Legacy {
                continue;
            }
            for hy in [None, h] {
                let t = Table::with_hybrid(p, hy);
                let max_ext = t.query(0x8000_0000, 0, 0)[0];
                assert!(
                    max_ext >= 0x8000_0006,
                    "{name}: max extended leaf {max_ext:#x}"
                );
                for cpu in 0..8 {
                    let line = t.query(0x8000_0006, 0, cpu)[2] & 0xff;
                    assert_ne!(line, 0, "{name} hybrid {}: cpu {cpu}", hy.is_some());
                }
            }
        }
    }

    /// What the extended range reads on every non-legacy profile: max 0x80000008,
    /// the brand, 0x80000006 as leaf 4.2 (8 MiB, 16-way, 64-byte lines without the hybrid
    /// table), 0x80000007's EDX, address sizes; above 0x80000008 still the max basic leaf.
    #[test]
    fn extended_leaves_of_every_profile() {
        for &(name, p) in PROFILES {
            let t = Table::new(p);
            if p == Profile::Legacy {
                assert_eq!(t.query(0x8000_0000, 0, 0), [0; 4], "{name}");
                continue;
            }
            assert_eq!(t.query(0x8000_0000, 0, 0)[0], 0x8000_0008, "{name}");
            assert_eq!(
                &t.query(0x8000_0002, 0, 0)[0].to_le_bytes(),
                &brand()[..4],
                "{name}"
            );
            assert_eq!(t.query(0x8000_0006, 0, 0), [0, 0, 0x2000_8040, 0], "{name}");
            assert_eq!(t.query(0x8000_0007, 0, 0), [0, 0, 0, t.e7_edx], "{name}");
            assert_eq!(t.query(0x8000_0008, 0, 0), [0x3027, 0, 0, 0], "{name}");
            assert_eq!(
                t.query(0x8000_0009, 0, 0),
                t.query(t.max_basic, 0, 0),
                "{name}: Intel's rule above the max"
            );
        }
    }
}
