//! Self-check for the persistent translated-code cache (x86-emulator.md 10.10, increment 1):
//! a block's code must hold no host address particular to this process except where a
//! relocation says so ([`super::translate::Out::hrelocs`], the stub branches). The scanner
//! decodes every MOVZ/MOVN + MOVK chain in a block and reports the values that fall in the
//! emulator dylib, a code cache or the block's data area without a relocation there.
//! The relocatable heap objects (body words, native bindings' aux words) are matched by
//! value too. `VMMATE_X86_TC_SCAN=1`: every block translated is scanned; the totals and the
//! first findings are printed at process exit ([`report`]).
//!
//! `VMMATE_X86_TC_PERTURB=1`: every block is translated twice, the second time with every
//! per-block host value moved by [`SALT`] where the translator reads it (`Jit::perturb_salt`:
//! the native bindings' functions, aux words and contexts, body words, system-call targets)
//! and its interpreter-helper instructions at other addresses; the two codes must be equal
//! except at the relocations, and record the same relocations ([`perturb_compare`]).
//! Together with the scanner (which covers the addresses that do not move within a process:
//! the dylib, caches, data area, body and aux words, the hosts' binding tables registered
//! with [`register_range`], the ARM64EC images of system-call targets) a host address that
//! escaped the relocation set shows.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static SCANNED: AtomicU64 = AtomicU64::new(0);
static FOUND: AtomicU64 = AtomicU64::new(0);
static PRINTED: AtomicU64 = AtomicU64::new(0);
static PERTURBED: AtomicU64 = AtomicU64::new(0);
static PERTURB_DIFF: AtomicU64 = AtomicU64::new(0);

/// What the perturbation check's second translation adds to every per-block host value.
pub(crate) const SALT: u64 = 0x0012_3450_0000;

/// Host ranges a block must not hold addresses in unrelocated, registered by the host (its
/// binding tables) or found by the scan (ARM64EC images of system-call targets).
static RANGES: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());

/// Register host memory `[lo, hi)` whose addresses generated code must hold only relocated
/// (vmmate-xtajit: its native-binding table, which aux words point into).
pub fn register_range(lo: u64, hi: u64) {
    if lo < hi {
        let mut r = RANGES.lock().unwrap_or_else(|e| e.into_inner());
        if !r.contains(&(lo, hi)) {
            r.push((lo, hi));
        }
    }
}

/// `a` lies in a PE image (an ARM64EC system-call target): register the image's range (its
/// MZ header at a 64 KiB boundary at most 32 MiB below, SizeOfImage from its PE header). Only
/// readable pages are read (a guard page must never be touched: xcopy recovers from faults
/// but a guard page's first touch changes its state), and the walk stops at the first
/// unreadable one.
///
/// (The image is guest-visible memory: a block that holds a guest address inside it as a
/// constant, x64 code of that image, would be reported too; diagnostic only. Ranges are
/// never dropped when an image goes away.)
pub(crate) fn note_image_of(a: u64) {
    if RANGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|&(lo, hi)| a >= lo && a < hi)
    {
        return;
    }
    let mut base = a & !0xffff;
    for _ in 0..512 {
        if !super::code_readable(base) || !super::code_readable(base + 49) {
            return;
        }
        if let Some(mz) = super::xcopy::read::<64>(base)
            && mz[..2] == *b"MZ"
        {
            let lfanew = u32::from_le_bytes(mz[60..64].try_into().unwrap()) as u64;
            if lfanew < 0x1000
                && super::code_readable(base + lfanew)
                && super::code_readable(base + lfanew + 0x51)
                && let Some(pe) = super::xcopy::read::<0x60>(base + lfanew)
                && pe[..4] == *b"PE\0\0"
            {
                let size = u32::from_le_bytes(pe[24 + 56..24 + 60].try_into().unwrap()) as u64;
                if a < base + size {
                    register_range(base, base + size);
                }
            }
            return;
        }
        if base < 0x10000 {
            return;
        }
        base -= 0x10000;
    }
}

pub(crate) fn perturb_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_TC_PERTURB").is_ok_and(|v| v == "1"))
}

/// Two translations of block `rip` (both unplaced): equal except at the words `masked`?
/// `same_relocs`: both recorded the same relocations (kinds and places).
pub(crate) fn perturb_compare(rip: u64, a: &[u32], b: &[u32], masked: &[usize], same_relocs: bool) {
    PERTURBED.fetch_add(1, Relaxed);
    let mut diff: Vec<usize> = (0..a.len().max(b.len()))
        .filter(|k| !masked.contains(k) && a.get(*k) != b.get(*k))
        .collect();
    if !same_relocs && diff.is_empty() {
        // (reported at word 0)
        diff.push(0);
    }
    if !diff.is_empty() {
        PERTURB_DIFF.fetch_add(1, Relaxed);
        if PRINTED.fetch_add(1, Relaxed) < 20 {
            eprintln!(
                "vmmate-x86: tcperturb block {rip:#x}: {} words differ outside relocations (first at {}: {:#010x} vs {:#010x})",
                diff.len(),
                diff[0],
                a.get(diff[0]).copied().unwrap_or(0),
                b.get(diff[0]).copied().unwrap_or(0)
            );
        }
    }
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_TC_SCAN").is_ok_and(|v| v == "1"))
}

/// The address range of the image (dylib) this code is in.
fn dylib_range() -> (u64, u64) {
    static R: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *R.get_or_init(|| {
        // SAFETY: dladdr of our own function; the Mach-O header of a loaded image is mapped
        // and its load commands lie right after it.
        unsafe {
            let mut info: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(dylib_range as *const libc::c_void, &mut info) == 0
                || info.dli_fbase.is_null()
            {
                return (0, 0);
            }
            let base = info.dli_fbase as u64;
            let ncmds = *((base + 16) as *const u32);
            let mut lc = base + 32;
            let (mut lo, mut hi, mut text) = (u64::MAX, 0u64, None);
            for _ in 0..ncmds {
                let cmd = *(lc as *const u32);
                let size = *((lc + 4) as *const u32) as u64;
                if cmd == 0x19 {
                    // LC_SEGMENT_64: segname[16] at +8, vmaddr at +24, vmsize at +32
                    let name = std::slice::from_raw_parts((lc + 8) as *const u8, 16);
                    let vmaddr = *((lc + 24) as *const u64);
                    let vmsize = *((lc + 32) as *const u64);
                    if name.starts_with(b"__TEXT\0") {
                        text = Some(vmaddr);
                    }
                    if vmsize != 0 && !name.starts_with(b"__PAGEZERO") {
                        lo = lo.min(vmaddr);
                        hi = hi.max(vmaddr + vmsize);
                    }
                }
                lc += size;
            }
            match text {
                Some(t) if lo < hi => {
                    let slide = base.wrapping_sub(t);
                    (lo.wrapping_add(slide), hi.wrapping_add(slide))
                }
                _ => (0, 0),
            }
        }
    })
}

/// Is `v` a host address of this process that a block must not hold unrelocated?
fn is_host(v: u64, data: (u64, u64), heap: &[(u64, u64)], reg: &[(u64, u64)]) -> bool {
    let (lo, hi) = dylib_range();
    let inr = |r: &[(u64, u64)]| r.iter().any(|&(lo, hi)| v >= lo && v < hi);
    (v >= lo && v < hi)
        || super::cache::contains(v)
        || (v >= data.0 && v < data.1)
        || inr(heap)
        || inr(reg)
}

/// The constants `code` loads with MOVZ/MOVN + MOVK chains: (word index, value).
pub(crate) fn constants(code: &[u32]) -> Vec<(usize, u64)> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < code.len() {
        let w = code[k];
        // 64-bit MOVZ (0xd28...) or MOVN (0x928...), or ORR Xd, XZR, #imm (a bitmask
        // immediate, which `Asm::mov_imm` emits for repeating patterns)
        let movz = w & 0xff80_0000 == 0xd280_0000;
        let movn = w & 0xff80_0000 == 0x9280_0000;
        let orr = w & 0xff80_0000 == 0xb200_0000 && (w >> 5) & 31 == 31;
        let rd = w & 31;
        let hw = (w >> 21) & 3;
        let imm = ((w >> 5) & 0xffff) as u64;
        let mut v = if movz {
            imm << (16 * hw)
        } else if movn {
            !(imm << (16 * hw))
        } else if orr
            && let Some(v) =
                super::a64::decode_logical_imm((w >> 22) & 1, (w >> 16) & 63, (w >> 10) & 63, 64)
        {
            v
        } else {
            k += 1;
            continue;
        };
        let start = k;
        k += 1;
        while k < code.len() {
            let m = code[k];
            if m & 0xff80_0000 != 0xf280_0000 || m & 31 != rd {
                break;
            }
            let hw = (m >> 21) & 3;
            let imm = ((m >> 5) & 0xffff) as u64;
            v = (v & !(0xffff << (16 * hw))) | imm << (16 * hw);
            k += 1;
        }
        out.push((start, v));
    }
    out
}

/// Scan a block (`rip`; its code placed at `host`): host addresses not at a relocation.
pub(crate) fn scan(rip: u64, code: &[u32], allowed: &[u32], data: (u64, u64), heap: &[(u64, u64)]) {
    SCANNED.fetch_add(1, Relaxed);
    let reg = RANGES.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (k, v) in constants(code) {
        if is_host(v, data, heap, &reg) && !allowed.contains(&(4 * k as u32)) {
            FOUND.fetch_add(1, Relaxed);
            if PRINTED.fetch_add(1, Relaxed) < 20 {
                eprintln!(
                    "vmmate-x86: tcscan block {rip:#x}: host address {v:#x} at word {k} without a relocation"
                );
            }
        }
    }
}

/// At exit: the totals.
pub fn report() {
    if on() {
        eprintln!(
            "vmmate-x86: tcscan: {} blocks scanned, {} host addresses without a relocation",
            SCANNED.load(Relaxed),
            FOUND.load(Relaxed)
        );
    }
    if perturb_on() {
        eprintln!(
            "vmmate-x86: tcperturb: {} blocks translated twice, {} differ outside relocations",
            PERTURBED.load(Relaxed),
            PERTURB_DIFF.load(Relaxed)
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn decodes_constant_chains() {
        let mut a = super::super::a64::Asm::new();
        a.mov_imm_fixed(16, 0x1234_5678_9abc_def0);
        a.mov_imm(true, 17, 0xffff_ffff_ffff_0001);
        a.mov_imm(true, 3, 0x7_0000);
        let c = super::constants(&a.code);
        assert_eq!(c[0], (0, 0x1234_5678_9abc_def0));
        assert!(c.iter().any(|&(_, v)| v == 0xffff_ffff_ffff_0001));
        assert!(c.iter().any(|&(_, v)| v == 0x7_0000));
        assert_eq!(
            super::super::a64::mov_imm_fixed_value(&a.code, 0),
            Some(0x1234_5678_9abc_def0)
        );
    }

    #[test]
    fn decodes_orr_immediates() {
        for v in [
            0x5555_5555_5555_5555u64,
            0x0000_7fff_0000_7fff,
            0xff00_ff00_ff00_ff00,
            0x0000_0001_0000_0001,
            0x3ff0,
        ] {
            let mut a = super::super::a64::Asm::new();
            a.mov_imm(true, 9, v);
            assert_eq!(a.code.len(), 1, "{v:#x} as one ORR");
            assert_eq!(super::constants(&a.code), vec![(0, v)], "{v:#x}");
        }
    }
}
