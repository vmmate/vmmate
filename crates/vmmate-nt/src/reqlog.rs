// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The K9 census request log's line (`<prefix>/.vmmate-reqlog`, engine patches 0050/0054 and
//! patches-arm64ec/0040), formatted without libc (KAPC-T75, engine patch arm64ec/0064).
//!
//! Since 0040, `server_call_unlocked` logs every request, also the `select` that `server_select`
//! sends from SIGUSR1's suspend handler (`susp_run` -> `wait_suspend_no_kapc`). ntdll's
//! `reqlog_write` formatted with `snprintf`, which takes libc's locale lock: a suspend that
//! interrupted another `snprintf` on that thread (`+syscall`'s `trace_syscall`, or
//! `reqlog_write` itself) aborted the process on the recursive `os_unfair_lock` (kapcstress: the
//! child died, its parent's maps failed with STATUS_PROCESS_IS_TERMINATING). `core::fmt` into a
//! caller's buffer takes no lock and allocates nothing, so the line is safe in a signal handler.
//! The text is `reqlog_write`'s, byte for byte.

use core::fmt::Write;

/// `"<tid> <code> <ret>"`: every request.
pub const PLAIN: u32 = 0;
/// `"<tid> <code> M <msg> <win>"`: a get_message that succeeded (`v[0]`, `v[1]`).
pub const MESSAGE: u32 = 1;
/// `"<tid> <code> <ret> S <v0> <v1> <v2> <v3>"`: set_window_pos / set_window_info with the
/// request fields patch 0054 noted.
pub const WINDOW: u32 = 2;

struct Slice<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl Write for Slice<'_> {
    /// Truncates silently when full.
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.out.len() - self.len);
        self.out[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Formats one request-log line (newline included) into `out`; returns its length, at most
/// `out.len()`. An unknown `kind` is [`PLAIN`].
pub fn line(out: &mut [u8], kind: u32, tid: u32, code: u32, ret: u32, v: [u32; 4]) -> usize {
    let mut s = Slice { out, len: 0 };
    let _ = match kind {
        MESSAGE => writeln!(s, "{tid:04x} {code} M {:x} {:x}", v[0], v[1]),
        WINDOW => writeln!(
            s,
            "{tid:04x} {code} {ret:x} S {:x} {:x} {:x} {:x}",
            v[0], v[1], v[2], v[3]
        ),
        _ => writeln!(s, "{tid:04x} {code} {ret:x}"),
    };
    s.len
}

/// ntdll's `reqlog_write`: [`line`] into `buf` (`size` bytes); `v` is the 4 request fields
/// (patch 0054's `reqlog_pre`), or null.
///
/// # Safety
/// `buf` is writable for `size` bytes; `v` is null or readable for 4 `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_reqlog_line(
    buf: *mut u8,
    size: usize,
    kind: u32,
    tid: u32,
    code: u32,
    ret: u32,
    v: *const u32,
) -> usize {
    if buf.is_null() || size == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    let out = unsafe { core::slice::from_raw_parts_mut(buf, size) };
    let v = if v.is_null() {
        [0; 4]
    } else {
        // SAFETY: caller contract (null or 4 readable u32).
        unsafe { v.cast::<[u32; 4]>().read_unaligned() }
    };
    line(out, kind, tid, code, ret, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(kind: u32, tid: u32, code: u32, ret: u32, v: [u32; 4]) -> String {
        let mut b = [0u8; 96];
        let n = line(&mut b, kind, tid, code, ret, v);
        String::from_utf8(b[..n].to_vec()).unwrap()
    }

    /// The same text as the snprintf formats it replaces ("%04x %u %x\n", "%04x %u M %x %x\n",
    /// "%04x %u %x S %x %x %x %x\n").
    #[test]
    fn same_text_as_snprintf() {
        assert_eq!(text(PLAIN, 0x24, 7, 0, [0; 4]), "0024 7 0\n");
        assert_eq!(
            text(PLAIN, 0x12345, 301, 0xc000_010a, [0; 4]),
            "12345 301 c000010a\n"
        );
        assert_eq!(
            text(MESSAGE, 0x5c, 42, 0, [0x113, 0x1_0062, 0, 0]),
            "005c 42 M 113 10062\n"
        );
        assert_eq!(
            text(WINDOW, 0x3, 99, 0x103, [0x2_0040, 0, 0x14, 1]),
            "0003 99 103 S 20040 0 14 1\n"
        );
        assert_eq!(text(17, 0x24, 7, 1, [9; 4]), "0024 7 1\n");
    }

    #[test]
    fn longest_line_fits_reqlog_write_buffer() {
        let n = text(WINDOW, u32::MAX, u32::MAX, u32::MAX, [u32::MAX; 4]).len();
        assert!(n <= 96, "{n}");
    }

    #[test]
    fn truncates_to_the_buffer() {
        let mut b = [0xaau8; 6];
        assert_eq!(line(&mut b, PLAIN, 0x24, 7, 0, [0; 4]), 6);
        assert_eq!(&b, b"0024 7");
        let mut one = [0u8; 1];
        // SAFETY: a 1-byte buffer and a null field pointer.
        let n = unsafe { vmm_reqlog_line(one.as_mut_ptr(), 1, PLAIN, 1, 2, 3, core::ptr::null()) };
        assert_eq!(n, 1);
        let null = core::ptr::null_mut();
        // SAFETY: a null buffer is refused before any access.
        let n = unsafe { vmm_reqlog_line(null, 96, PLAIN, 1, 2, 3, core::ptr::null()) };
        assert_eq!(n, 0);
    }

    #[test]
    fn ffi_reads_the_four_fields() {
        let mut b = [0u8; 96];
        let v = [1u32, 2, 3, 4];
        // SAFETY: a 96-byte buffer, 4 fields.
        let n = unsafe { vmm_reqlog_line(b.as_mut_ptr(), b.len(), WINDOW, 1, 2, 0, v.as_ptr()) };
        assert_eq!(&b[..n], b"0001 2 0 S 1 2 3 4\n");
    }
}
