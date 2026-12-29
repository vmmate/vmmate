//! FP state at the provider boundary (A' item 8). The guest's live rounding and flush state (MXCSR,
//! which xtajit keeps in the host FPCR while it runs i686 code) must never reach the native core's
//! float code: viewport, clear colour, blend factor and depth math would round differently from the
//! i686 front's. Every provider entry runs inside an [Fpcr] guard: FPCR saved, set to the IEEE
//! default (round to nearest, no flush to zero, no default NaN, traps off, FEAT_AFP's FIZ/AH/NEP off)
//! and restored when the guard drops. x86_64 host builds (the stream differential) do the same with
//! MXCSR. Faults never unwind through a guard (H1: copy_in and copy_out return Err), so Drop always
//! runs.

/// The IEEE default the core's float code assumes.
#[cfg(target_arch = "aarch64")]
const DEFAULT: u64 = 0;
#[cfg(target_arch = "x86_64")]
const DEFAULT: u32 = 0x1f80;

#[must_use = "the guest's FP state is restored when the guard drops"]
pub struct Fpcr {
    #[cfg(target_arch = "aarch64")]
    saved: u64,
    #[cfg(target_arch = "x86_64")]
    saved: u32,
}

impl Fpcr {
    /// Saves the caller's FP control state and installs the default.
    #[inline]
    pub fn enter() -> Fpcr {
        let saved = read();
        if saved != DEFAULT {
            write(DEFAULT);
        }
        Fpcr { saved }
    }
}

impl Drop for Fpcr {
    #[inline]
    fn drop(&mut self) {
        if self.saved != DEFAULT {
            write(self.saved);
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
pub(crate) fn read() -> u64 {
    let v: u64;
    // SAFETY: reading FPCR has no side effects.
    unsafe {
        core::arch::asm!("mrs {}, fpcr", out(reg) v, options(nomem, nostack, preserves_flags))
    };
    v
}

#[cfg(target_arch = "aarch64")]
#[inline]
pub(crate) fn write(v: u64) {
    // SAFETY: FPCR only changes FP rounding, flushing and trap behaviour of this thread.
    unsafe { core::arch::asm!("msr fpcr, {}", in(reg) v, options(nostack, preserves_flags)) };
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn read() -> u32 {
    let mut v: u32 = 0;
    // SAFETY: stores MXCSR into a local.
    unsafe { core::arch::asm!("stmxcsr [{}]", in(reg) &mut v, options(nostack, preserves_flags)) };
    v
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn write(v: u32) {
    // SAFETY: MXCSR only changes SSE rounding, flushing and exception masking of this thread.
    unsafe { core::arch::asm!("ldmxcsr [{}]", in(reg) &v, options(nostack, preserves_flags)) };
}

/// Odd guest FP states the tests and the stream differential run under: round toward zero with
/// flush to zero, and round up with default NaN.
#[cfg(all(test, target_arch = "aarch64"))]
pub(crate) const ODD: [u64; 2] = [3 << 22 | 1 << 24, 1 << 22 | 1 << 25];
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) const ODD: [u32; 2] = [0x7f80 | 0x8040, 0x5f80];

#[cfg(test)]
mod tests {
    use super::*;

    #[inline(never)]
    fn third(x: f32) -> f32 {
        std::hint::black_box(x) / 3.0
    }

    /// MXCSR's sticky exception flags (the guard restores control, the code it ran may raise flags).
    #[cfg(target_arch = "x86_64")]
    const STATUS: u32 = 0x3f;
    #[cfg(target_arch = "aarch64")]
    const STATUS: u64 = 0;

    #[test]
    fn guard_installs_the_default_and_restores_the_guest_state() {
        let bits = || (third(1.0).to_bits(), third(-1.0).to_bits());
        let nearest = bits();
        for odd in ODD {
            write(odd);
            assert_ne!(bits(), nearest, "{odd:#x} rounds differently");
            {
                let _g = Fpcr::enter();
                assert_eq!(read() & !STATUS, DEFAULT);
                assert_eq!(bits(), nearest);
                let tiny = std::hint::black_box(f32::from_bits(1)) * 1.0;
                assert_eq!(tiny.to_bits(), 1, "denormals are not flushed");
            }
            assert_eq!(read() & !STATUS, odd, "the guest's control bits come back");
            write(DEFAULT);
        }
    }

    #[test]
    fn guard_is_free_when_the_state_is_already_the_default() {
        write(DEFAULT);
        let g = Fpcr::enter();
        assert_eq!(g.saved, DEFAULT);
        drop(g);
        assert_eq!(read(), DEFAULT);
    }
}
