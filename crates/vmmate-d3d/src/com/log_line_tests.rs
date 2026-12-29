//! `log_line` with a broken standard error: the process's error handle is a pipe
//! whose reader is gone, so a write fails (EPIPE on the unix side, an error from WriteFile).
//! The line takes Wine's route (`__wine_dbg_write`) or the WriteFile fallback, never
//! `eprintln!`, which panics on that error (a release build aborts). The control writes through
//! std's stderr directly (libtest captures `eprintln!` without --nocapture).

use super::*;
use core::ffi::c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreatePipe(
        read: *mut *mut c_void,
        write: *mut *mut c_void,
        sa: *mut c_void,
        size: u32,
    ) -> i32;
    fn CloseHandle(h: *mut c_void) -> i32;
    fn GetStdHandle(which: u32) -> *mut c_void;
    fn SetStdHandle(which: u32, h: *mut c_void) -> i32;
}

const STD_ERROR_HANDLE: u32 = -12i32 as u32;

#[test]
fn log_line_survives_a_closed_stderr_pipe() {
    let long = "key=value ".repeat(120);
    // SAFETY: a pipe of our own; the standard error handle is swapped for its write end and
    // restored before the handles are closed (the lib tests run one at a time).
    unsafe {
        let (mut r, mut w) = (core::ptr::null_mut(), core::ptr::null_mut());
        assert_ne!(CreatePipe(&mut r, &mut w, core::ptr::null_mut(), 0), 0);
        assert_ne!(CloseHandle(r), 0);
        let old = GetStdHandle(STD_ERROR_HANDLE);
        assert_ne!(SetStdHandle(STD_ERROR_HANDLE, w), 0);
        log_line("log_line_survives_a_closed_stderr_pipe: short");
        log_line(&long);
        vmmate_gpucmd::diag::write_std_handle(b"vmmate-d3d: WriteFile route, reader gone\n");
        let control =
            std::io::Write::write_all(&mut std::io::stderr(), b"vmmate-d3d: std control\n");
        SetStdHandle(STD_ERROR_HANDLE, old);
        CloseHandle(w);
        assert!(
            control.is_err(),
            "std's stderr fails on the same closed pipe (eprintln! panics on that error)"
        );
    }
}
