//! vmmate's FAudio kernel module (OPT-PLAT-RT item 7, docs/designs/faudio-native-i386.md).
//!
//! Wine's i386 FAudio (xaudio2_*, xactengine*) loads `vmmate_faudio.dll` by name when
//! `VMMATE_FAUDIO_NATIVE=1` (engine glue patch), checks `vmmate_faudio_version` and routes its
//! convert, resample, mix and amplify calls to `vmmate_faudio_kernel(job)`. VMMate's x86 emulator
//! binds that export to vmmate-dsmix's `faudio` kernels built for arm64 (vmmate-xtajit ndll.rs,
//! `Kind::FaMix`); unbound, it runs here, translated. A refused job returns 1 and the glue runs
//! FAudio's own function. The 64-bit faces exist because a glue module ships on every face; they
//! refuse every job (64-bit FAudio is native already and never loads this module).

/// The C ABI the FAudio glue calls (GetProcAddress on vmmate_faudio.dll). The exports are
/// [`vmmate_modrt::exports!`]'s (build-module.py takes the module's table from them); none of them
/// declines to the module runtime: there is no Wine copy behind them.
pub mod abi {
    use vmmate_dsmix::faudio::{FA_ABI_VERSION, FaJob32};

    vmmate_modrt::exports! {
        module FAUDIO = "vmmate_faudio", abi "C";
        fn vmmate_faudio_version() -> u32 => version;
        fn vmmate_faudio_kernel(job: *mut FaJob32) -> u32 => kernel;
    }

    fn version() -> Option<u32> {
        Some(FA_ABI_VERSION)
    }

    /// # Safety
    /// `job` is a job in the calling process's memory (checked again before use).
    #[cfg(target_pointer_width = "32")]
    unsafe fn kernel(job: *mut FaJob32) -> Option<u32> {
        // SAFETY: the caller's contract.
        Some(unsafe { vmmate_dsmix::faudio::run_fa_job32(job) })
    }

    /// # Safety
    /// None: a 64-bit process has no 32-bit job to run.
    #[cfg(not(target_pointer_width = "32"))]
    unsafe fn kernel(_: *mut FaJob32) -> Option<u32> {
        Some(vmmate_dsmix::JOB_INVALID)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_the_kernel_abi() {
        assert_eq!(vmmate_dsmix::faudio::FA_ABI_VERSION, 1);
    }
}
