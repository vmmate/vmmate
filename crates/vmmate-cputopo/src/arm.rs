// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cputopo/LICENSE)
//! Windows' ARM64 processor features from Apple's `hw.optional.arm.FEAT_*` sysctls
//! (written from Microsoft's `IsProcessorFeaturePresent` documentation, the `PF_*`
//! indexes of the Windows SDK's winnt.h and Apple's "Determining Instruction Set Characteristics").
//!
//! Windows keeps two tables: `KUSER_SHARED_DATA.ProcessorFeatures`, one byte per index below
//! [`PROCESSOR_FEATURE_MAX`], and the extended bitmap `SystemProcessorFeaturesBitMapInformation`
//! returns, [`EXT_WORDS`] 64-bit words for the indexes from 64 up. Wine fills both from
//! /proc/cpuinfo on Linux only, so on macOS a native ARM64 app is told there is no CRC32, AES, LSE
//! or dot product and takes its software paths.
//!
//! M1 is the floor: a feature every M1 has ([`M1_FLOOR`]) is present when its sysctl cannot be
//! read (a macOS that predates the name) and absent only when the sysctl says 0; anything newer
//! (I8MM, BF16, SME...) only when the sysctl says 1. [`BASE`] (FP, NEON, divide, 64-bit atomic
//! loads and stores, FMA, v8) is what every ARM64 CPU has, so Windows on ARM64 always reports it. No SVE:
//! Apple has none outside streaming mode.

/// `PROCESSOR_FEATURE_MAX`: `ProcessorFeatures` holds the indexes below it.
pub const PROCESSOR_FEATURE_MAX: usize = 64;
/// Words of the extended bitmap (indexes 64..192).
pub const EXT_WORDS: usize = 2;

pub const PF_ARM_VFP_32_REGISTERS_AVAILABLE: u32 = 18;
pub const PF_ARM_NEON_INSTRUCTIONS_AVAILABLE: u32 = 19;
pub const PF_ARM_DIVIDE_INSTRUCTION_AVAILABLE: u32 = 24;
pub const PF_ARM_64BIT_LOADSTORE_ATOMIC: u32 = 25;
pub const PF_ARM_FMAC_INSTRUCTIONS_AVAILABLE: u32 = 27;
pub const PF_ARM_V8_INSTRUCTIONS_AVAILABLE: u32 = 29;
/// What every ARMv8-A AArch64 CPU has (FP and NEON, SDIV/UDIV, single-copy atomic 64-bit loads and
/// stores, fused multiply-add, the v8 instructions), so Windows on ARM64 always reports them. Wine's
/// macOS path sets only 29 of the last four.
pub const BASE: [u32; 6] = [
    PF_ARM_VFP_32_REGISTERS_AVAILABLE,
    PF_ARM_NEON_INSTRUCTIONS_AVAILABLE,
    PF_ARM_DIVIDE_INSTRUCTION_AVAILABLE,
    PF_ARM_64BIT_LOADSTORE_ATOMIC,
    PF_ARM_FMAC_INSTRUCTIONS_AVAILABLE,
    PF_ARM_V8_INSTRUCTIONS_AVAILABLE,
];

/// The FEAT_* names every M1 has (`sysctl hw.optional.arm` on an M1 Pro; vmmate-hostcaps'
/// `M1_BASELINE` plus the crypto names, limited to the ones a Windows feature needs or implies).
pub const M1_FLOOR: &[&str] = &[
    "FEAT_LSE",
    "FEAT_LSE2",
    "FEAT_LRCPC",
    "FEAT_CRC32",
    "FEAT_AES",
    "FEAT_PMULL",
    "FEAT_SHA1",
    "FEAT_SHA256",
    "FEAT_SHA512",
    "FEAT_SHA3",
    "FEAT_DotProd",
    "FEAT_FP16",
    "FEAT_JSCVT",
    "FEAT_FCMA",
    "FEAT_RDM",
];

/// Each Windows feature reported here and the FEAT_* names it needs (all of them). No SME
/// (`PF_ARM_SME_*`, 70 and up) even on an M4: Wine's context and exception paths do not save ZA or
/// the streaming mode, so an app told it may use SME could lose that state across an exception.
pub const MAP: &[(u32, &[&str])] = &[
    // PF_ARM_V8_CRYPTO_INSTRUCTIONS_AVAILABLE: AES, PMULL, SHA1 and SHA2 together
    (30, &["FEAT_AES", "FEAT_PMULL", "FEAT_SHA1", "FEAT_SHA256"]),
    (31, &["FEAT_CRC32"]),   // PF_ARM_V8_CRC32_INSTRUCTIONS_AVAILABLE
    (34, &["FEAT_LSE"]),     // PF_ARM_V81_ATOMIC_INSTRUCTIONS_AVAILABLE
    (43, &["FEAT_DotProd"]), // PF_ARM_V82_DP_INSTRUCTIONS_AVAILABLE
    (44, &["FEAT_JSCVT"]),   // PF_ARM_V83_JSCVT_INSTRUCTIONS_AVAILABLE
    (45, &["FEAT_LRCPC"]),   // PF_ARM_V83_LRCPC_INSTRUCTIONS_AVAILABLE
    (62, &["FEAT_LSE2"]),    // PF_ARM_LSE2_AVAILABLE
    (64, &["FEAT_SHA3"]),    // PF_ARM_SHA3_INSTRUCTIONS_AVAILABLE
    (65, &["FEAT_SHA512"]),  // PF_ARM_SHA512_INSTRUCTIONS_AVAILABLE
    (66, &["FEAT_I8MM"]),    // PF_ARM_V82_I8MM_INSTRUCTIONS_AVAILABLE
    (67, &["FEAT_FP16"]),    // PF_ARM_V82_FP16_INSTRUCTIONS_AVAILABLE
    (68, &["FEAT_BF16"]),    // PF_ARM_V86_BF16_INSTRUCTIONS_AVAILABLE
    (69, &["FEAT_EBF16"]),   // PF_ARM_V86_EBF16_INSTRUCTIONS_AVAILABLE
];

/// Both Windows tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Features {
    /// `ProcessorFeatures` (BOOLEANs).
    pub bytes: [u8; PROCESSOR_FEATURE_MAX],
    /// The extended bitmap: index `64 + i` is bit `i % 64` of word `i / 64`.
    pub ext: [u64; EXT_WORDS],
}

impl Features {
    pub const fn empty() -> Features {
        Features {
            bytes: [0; PROCESSOR_FEATURE_MAX],
            ext: [0; EXT_WORDS],
        }
    }

    pub fn has(&self, pf: u32) -> bool {
        let pf = pf as usize;
        match pf.checked_sub(PROCESSOR_FEATURE_MAX) {
            None => self.bytes[pf] != 0,
            Some(i) => i < EXT_WORDS * 64 && self.ext[i / 64] & (1u64 << (i % 64)) != 0,
        }
    }

    /// How many features are present.
    pub fn count(&self) -> u32 {
        self.bytes.iter().filter(|&&b| b != 0).count() as u32
            + self.ext.iter().map(|w| w.count_ones()).sum::<u32>()
    }

    fn set(&mut self, pf: u32) {
        let pf = pf as usize;
        match pf.checked_sub(PROCESSOR_FEATURE_MAX) {
            None => self.bytes[pf] = 1,
            Some(i) => self.ext[i / 64] |= 1u64 << (i % 64),
        }
    }
}

/// The Windows features of a host whose `hw.optional.arm.<name>` reads as `read(name)`: `Some`
/// with the sysctl's answer, `None` when it cannot be read. Each name is read at most once.
pub fn windows_features(mut read: impl FnMut(&str) -> Option<bool>) -> Features {
    let mut f = Features::empty();
    for pf in BASE {
        f.set(pf);
    }
    for &(pf, needs) in MAP {
        if needs
            .iter()
            .all(|&name| read(name).unwrap_or_else(|| M1_FLOOR.contains(&name)))
        {
            f.set(pf);
        }
    }
    f
}
