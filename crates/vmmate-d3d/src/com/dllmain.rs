//! The DLL's one `DllMain`: DLL_PROCESS_DETACH runs [`AT_DETACH`], a fixed list of
//! functions, in order; every other reason does nothing. A lane that needs work at detach (the
//! shared-fence census, the deferred totals, the a8-r8 summary) adds its function to the list
//! when it merges and never defines a `DllMain` of its own (two are a duplicate symbol). The
//! module sits inside `com` so the list reaches `com`'s private modules (`super::shared`,
//! `super::deferred`, `super::a8_detach`).
//!
//! When it runs: FreeLibrary of the last reference (`reserved` null) and process exit
//! (ExitProcess / RtlExitUserProcess: Wine's LdrShutdownProcess calls it with `reserved`
//! non-null after NtTerminateProcess(0) has ended every other thread, possibly inside a lock).
//! A process that is killed (TerminateProcess, a unix signal Wine does not turn into an exit, a
//! crash ended by winedbg) never calls it, so nothing prints then.
//!
//! What a detach function may do: it runs under the loader lock and, at exit, after the other
//! threads are gone. So no allocation (the heap lock may be held), no Rust lock (`Mutex::lock`;
//! a `try_lock` that skips is fine), no environment read, no thread start, no waiting, no panic
//! (it would abort the process inside DllMain). Lines go through `vmmate_gpucmd::diag::line`
//! (stack-formatted, one write, errors ignored).

use core::ffi::c_void;

/// What DLL_PROCESS_DETACH runs, in this order. Empty on main.
const AT_DETACH: &[fn()] = &[|| super::a8_detach::summaries(&mut super::a8_detach::write_raw)];

#[unsafe(no_mangle)]
#[allow(non_snake_case, reason = "the Windows entry point's name")]
extern "system" fn DllMain(_module: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    const DLL_PROCESS_DETACH: u32 = 0;
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        // before the game's DLSS SDK looks for the NGX core (ntdll calls only: safe under the
        // loader lock)
        crate::gpuident::sync_ngx_core(super::upscale::ngx_enabled());
    }
    if reason == DLL_PROCESS_DETACH {
        for f in AT_DETACH {
            f();
        }
    }
    1
}
