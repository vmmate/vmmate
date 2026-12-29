// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K4b slice 1 (docs/designs/k4b-io-pipes-console.md): pipe and console I/O without the round trips
//! that carry no information.
//!
//! **I/O finished in its own request (`io_done`, engine patch 0207 lane number).** A read, write
//! or ioctl the wineserver handles (named pipes, console objects, devices) and that finishes at once
//! still came back with a wait handle, and the caller made a second request (`select`) only to
//! collect that the wait was already satisfied: the server's `async_satisfied` stores the result,
//! signals the file object and closes the wait handle. With no event, APC or completion context
//! the caller asks (`VMM_REQ_IODONE`) for that step to run in the first request: the reply then has
//! no wait handle and the caller fills its IOSB from the reply, exactly as it does before the
//! select. Only final non-error statuses: an error that comes with a wait handle (socket asyncs are
//! marked pending, so their errors fill the IOSB too) keeps the wait, since the caller fills the IOSB
//! only for a non-error reply without one (`ws2_32:afd`'s `IOCTL_AFD_EVENT_SELECT` checks found
//! that). Handles opened for alertable synchronous I/O keep the wait (an alertable wait delivers
//! user APCs), and overlapped handles keep the wait too (synchronous handles only, as K4.2). The census found this select after about 60 % of all pipe I/O (node, cmd pipes,
//! python subprocess pipes, Electron's IPC).
//!
//! **Console calls on a pipe handle (`pipe_condrv`).** kernelbase asks console questions of
//! whatever a standard handle is: `GetConsoleMode` (the C runtime, before each write) and cmd's
//! `WriteConsoleW` before it falls back to `WriteFile`. On a pipe end the server answers them
//! without looking at anything but the handle: `STATUS_ACCESS_DENIED` when the handle lacks the
//! access the code asks for (its `get_handle_fd_obj` check), else `STATUS_NOT_SUPPORTED` (the
//! pipe's ioctl handler knows no console code). The handle mirror's type byte now tells a
//! pipe end ([`crate::obj::layout::ty::PIPE`]) from other file objects, so these are answered
//! here from the mirror entry. Only with no event (the server resets a given event before
//! failing). `dir | find` in cmd made 3 `GET_MODE` and 1 `WRITE_CONSOLE` per line written.
//!
//! **The same codes on a plain file or `NUL` (K7a, `file_condrv`).** cmd's `>file` and `>nul`
//! redirections make every program write into a plain file or `\\Device\\Null`, and each write asked
//! the server the same question first: `reg query HKLM\Software\Microsoft /s >nul` made 39,529
//! `IOCTL_CONDRV_WRITE_CONSOLE` requests (98.8 % of its requests; census in STATE-k7.md). The server
//! answers from the handle alone there too, after the same access check: a plain file's fd
//! (`file_ops`) takes `default_fd_ioctl`, which knows no console code (`STATUS_NOT_SUPPORTED`); a
//! Unix device (`create_unix_device`: `NUL`) has no device manager, so `create_irp` refuses with
//! `STATUS_FILE_DELETED`. The server publishes such device files with their own mirror type
//! ([`crate::obj::layout::ty::UNIX_DEVICE`], lane patch); directories, consoles, sockets and
//! driver devices still ask the server. Opt-in (`VMMATE_NT_ON=file_condrv`), in verify mode as
//! `pipe_condrv`.
//!
//! Switches: `io_done` is on by default since NPIPE (the VSCodium renderer crash seen with it is
//! baseline); off with `VMMATE_NT_OFF=io_done` or `VMMATE_NPIPE_INPROC=0`;
//! `VMMATE_NT_OFF=pipe_condrv`; both in the FILE family (`VMMATE_NT_FILE=0`). Verify mode (`VMMATE_NT_VERIFY=FILE`): `pipe_condrv` asks the server
//! too and compares; `io_done` is A/B-tested by its switch (the server does the same work, earlier).

use super::{FILE_FILE_CONDRV, FILE_IO_DONE, FILE_PIPE_CONDRV, FILE_VERIFY, ctr};
use crate::obj;

pub const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
pub const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;
pub const STATUS_FILE_DELETED: u32 = 0xC000_0123;
const STATUS_PENDING: u32 = 0x103;
/// `FILE_DEVICE_CONSOLE`: wine/condrv.h's codes are `CTL_CODE(FILE_DEVICE_CONSOLE, ...)`
const FILE_DEVICE_CONSOLE: u32 = 0x50;
const FILE_READ_DATA: u32 = 1;
const FILE_WRITE_DATA: u32 = 2;

/// The access a device I/O control code needs (the server's `ioctl` handler: bits 14-15).
pub fn code_access(code: u32) -> u32 {
    (code >> 14) & (FILE_READ_DATA | FILE_WRITE_DATA)
}

/// The server's answer to console code `code` on a pipe end whose handle grants `access`
/// (pure; tested). None: not a console code.
pub fn condrv_on_pipe(code: u32, access: u32) -> Option<u32> {
    if code >> 16 != FILE_DEVICE_CONSOLE {
        return None;
    }
    let need = code_access(code);
    Some(if access & need != need {
        STATUS_ACCESS_DENIED
    } else {
        STATUS_NOT_SUPPORTED
    })
}

/// The server's answer to console code `code` on a handle of mirror type `ty` granting `access`,
/// as far as the enabled `features` let this process answer it (pure; tested): with the counter
/// to bump, or None (ask the server).
pub fn condrv_answer(ty: u8, code: u32, access: u32, features: u32) -> Option<(u32, usize)> {
    use obj::layout::ty;
    let (unsupported, which) = match ty {
        ty::PIPE if features & FILE_PIPE_CONDRV != 0 => {
            (STATUS_NOT_SUPPORTED, ctr::PIPE_CONDRV_LOCAL)
        }
        // file_ops: default_fd_ioctl
        ty::FILE if features & FILE_FILE_CONDRV != 0 => {
            (STATUS_NOT_SUPPORTED, ctr::FILE_CONDRV_LOCAL)
        }
        // device_file of a device with no manager: create_irp
        ty::UNIX_DEVICE if features & FILE_FILE_CONDRV != 0 => {
            (STATUS_FILE_DELETED, ctr::DEV_CONDRV_LOCAL)
        }
        _ => return None,
    };
    let s = condrv_on_pipe(code, access)?;
    Some((
        if s == STATUS_NOT_SUPPORTED {
            unsupported
        } else {
            s
        },
        which,
    ))
}

/// What the mirror says `handle` answers to console code `code`: Some((status, counter)) when its
/// type is one this process answers for, None to ask the server.
fn predict(handle: u32, code: u32, features: u32) -> Option<(u32, usize)> {
    let e = obj::live(handle)?;
    condrv_answer(
        e.ty,
        code,
        e.access & !obj::layout::ACCESS_RESERVED,
        features,
    )
}

/// ntdll, `NtDeviceIoControlFile` with no event: the status to return for `code` on `handle`
/// without a request, or 0 (ask the server). In verify mode it never answers; use
/// [`vmm_pipe_condrv_predict`] and [`vmm_pipe_condrv_compare`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pipe_condrv(handle: u32, code: u32) -> u32 {
    let f = super::vmm_nt_file_features();
    if f & (FILE_PIPE_CONDRV | FILE_FILE_CONDRV) == 0
        || f & FILE_VERIFY != 0
        || code >> 16 != FILE_DEVICE_CONSOLE
    {
        return 0;
    }
    match predict(handle, code, f) {
        Some((s, which)) => {
            super::bump(which);
            s
        }
        None => 0,
    }
}

/// ntdll, verify mode, before the request: the predicted status, or 0 (no prediction).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pipe_condrv_predict(handle: u32, code: u32) -> u32 {
    let f = super::vmm_nt_file_features();
    if f & (FILE_PIPE_CONDRV | FILE_FILE_CONDRV) == 0
        || f & FILE_VERIFY == 0
        || code >> 16 != FILE_DEVICE_CONSOLE
    {
        return 0;
    }
    predict(handle, code, f).map_or(0, |p| p.0)
}

/// ntdll, verify mode, after the request: the server answered `status` where `predicted` was
/// expected. A pending answer cannot be compared.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pipe_condrv_compare(code: u32, predicted: u32, status: u32) {
    if status == STATUS_PENDING {
        super::bump(ctr::VRACED);
        return;
    }
    let same = status == predicted;
    if !same {
        static LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        if LOGGED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
            crate::log::line(format_args!(
                "verify file/pipe console code {code:#x}: predicted {predicted:#x}, the server answered {status:#x}"
            ));
        }
    }
    super::vmm_nt_file_count(ctr::VERIFY as u32, same as i32);
}

/// ntdll, before a read, write or ioctl request: 1 when it may ask the server to finish the I/O in
/// the same request (`VMM_REQ_IODONE`): the feature is on and nothing but the IOSB reports the
/// completion (no event, APC or completion context).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_done_ask(event: u64, apc: u64, apc_context: u64) -> i32 {
    (event == 0
        && apc == 0
        && apc_context == 0
        && super::vmm_nt_file_features() & FILE_IO_DONE != 0) as i32
}

/// ntdll, after a flagged request: 1 when the server finished it (no wait handle and a final,
/// non-error status), so the caller fills the IOSB from the reply.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_done_seen(status: u32, wait_handle: u32) -> i32 {
    let done = io_done(status, wait_handle);
    super::bump(if done {
        ctr::IO_DONE
    } else if wait_handle != 0 {
        ctr::IO_WAITED
    } else {
        ctr::IO_OTHER
    });
    done as i32
}

/// Whether a flagged request's reply says the server finished it (pure; tested): errors carry no
/// wait handle anyway and never fill the IOSB; `STATUS_PENDING` is still running.
pub fn io_done(status: u32, wait_handle: u32) -> bool {
    wait_handle == 0 && status != STATUS_PENDING && status >> 30 != 3
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CTL_CODE(device, function, METHOD_BUFFERED, access)
    const fn ctl(device: u32, function: u32, access: u32) -> u32 {
        device << 16 | access << 14 | function << 2
    }
    // wine/condrv.h
    const IOCTL_CONDRV_GET_MODE: u32 = ctl(0x50, 0, 1);
    const IOCTL_CONDRV_WRITE_CONSOLE: u32 = ctl(0x50, 30, 2);

    #[test]
    fn console_codes_by_mirror_type() {
        use crate::obj::layout::ty;
        let both = FILE_PIPE_CONDRV | FILE_FILE_CONDRV;
        // cmd's `>nul` / `>file`: GENERIC_WRITE | FILE_READ_ATTRIBUTES | SYNCHRONIZE, mapped
        let w = 0x0012_0196;
        let rw = w | 1;
        let wc = IOCTL_CONDRV_WRITE_CONSOLE;
        let gm = IOCTL_CONDRV_GET_MODE;
        // NUL: device_file without a manager -> FILE_DELETED after the access check
        assert_eq!(
            condrv_answer(ty::UNIX_DEVICE, wc, w, both),
            Some((STATUS_FILE_DELETED, ctr::DEV_CONDRV_LOCAL))
        );
        assert_eq!(
            condrv_answer(ty::UNIX_DEVICE, gm, w, both),
            Some((STATUS_ACCESS_DENIED, ctr::DEV_CONDRV_LOCAL))
        );
        assert_eq!(
            condrv_answer(ty::UNIX_DEVICE, gm, rw, both),
            Some((STATUS_FILE_DELETED, ctr::DEV_CONDRV_LOCAL))
        );
        // a plain file: default_fd_ioctl -> NOT_SUPPORTED after the access check
        assert_eq!(
            condrv_answer(ty::FILE, wc, w, both),
            Some((STATUS_NOT_SUPPORTED, ctr::FILE_CONDRV_LOCAL))
        );
        assert_eq!(
            condrv_answer(ty::FILE, gm, w, both),
            Some((STATUS_ACCESS_DENIED, ctr::FILE_CONDRV_LOCAL))
        );
        assert_eq!(
            condrv_answer(ty::PIPE, wc, w, both),
            Some((STATUS_NOT_SUPPORTED, ctr::PIPE_CONDRV_LOCAL))
        );
        // each switch covers only its own types
        assert_eq!(condrv_answer(ty::FILE, wc, w, FILE_PIPE_CONDRV), None);
        assert_eq!(
            condrv_answer(ty::UNIX_DEVICE, wc, w, FILE_PIPE_CONDRV),
            None
        );
        assert_eq!(condrv_answer(ty::PIPE, wc, w, FILE_FILE_CONDRV), None);
        // never answered here: directories (dir_ops), consoles/sockets/driver devices, others
        for t in [
            ty::DIRECTORY,
            ty::FILE_OTHER,
            ty::OTHER,
            ty::EVENT,
            ty::SECTION,
        ] {
            assert_eq!(condrv_answer(t, wc, w, both), None, "type {t}");
        }
        // not a console code
        assert_eq!(condrv_answer(ty::FILE, ctl(0x9, 1, 0), w, both), None);
        assert_eq!(
            condrv_answer(ty::UNIX_DEVICE, ctl(0x11, 3, 1), rw, both),
            None
        );
    }

    #[test]
    fn console_codes_on_a_pipe_end() {
        // the write end of CreatePipe: GENERIC_WRITE | FILE_READ_ATTRIBUTES | SYNCHRONIZE, mapped
        let write_end = 0x0012_0196;
        let read_end = 0x0012_0089 | 0x0010_0000;
        assert_eq!(
            condrv_on_pipe(IOCTL_CONDRV_GET_MODE, write_end),
            Some(STATUS_ACCESS_DENIED),
            "GET_MODE needs read access (cmd's stdout redirected to a pipe)"
        );
        assert_eq!(
            condrv_on_pipe(IOCTL_CONDRV_WRITE_CONSOLE, write_end),
            Some(STATUS_NOT_SUPPORTED)
        );
        assert_eq!(
            condrv_on_pipe(IOCTL_CONDRV_GET_MODE, read_end),
            Some(STATUS_NOT_SUPPORTED)
        );
        assert_eq!(
            condrv_on_pipe(IOCTL_CONDRV_WRITE_CONSOLE, read_end),
            Some(STATUS_ACCESS_DENIED)
        );
        // FSCTL_PIPE_PEEK and an AFD code are not console codes
        assert_eq!(condrv_on_pipe(ctl(0x11, 3, 1), write_end), None);
        assert_eq!(condrv_on_pipe(ctl(0x12, 0x11, 0), write_end), None);
        // FILE_ANY_ACCESS console code: never denied
        assert_eq!(
            condrv_on_pipe(ctl(0x50, 3, 0), 0),
            Some(STATUS_NOT_SUPPORTED)
        );
    }

    #[test]
    fn finished_replies() {
        assert!(io_done(0, 0));
        assert!(
            io_done(0x8000_0005, 0),
            "a message pipe's BUFFER_OVERFLOW is a result"
        );
        assert!(!io_done(0, 0x58), "a wait handle: the usual path");
        assert!(
            !io_done(STATUS_PENDING, 0),
            "an overlapped I/O still running"
        );
        assert!(
            !io_done(STATUS_NOT_SUPPORTED, 0),
            "errors never fill the IOSB"
        );
        assert!(!io_done(0xC000_014B, 0));
    }
}
