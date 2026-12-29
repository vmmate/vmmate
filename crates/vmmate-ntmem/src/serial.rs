// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Darwin serial-port semantics for Wine's `dlls/ntdll/unix/serial.c` (patch 0022).
//! The C side keeps the Windows ioctl plumbing and calls in here for what
//! differs on macOS:
//!
//! - **Line speed.** Darwin's termios speeds are the bit rates themselves (`B9600 == 9600`)
//!   and only 0..=230400 (plus 7200, 14400, 28800, 76800) are named, so Wine's Linux-shaped
//!   tables refused every other rate both ways: `GetCommState` failed with
//!   STATUS_INVALID_PARAMETER on a port left at e.g. 250000 bit/s, and 460800, 921600, 1M,
//!   2M (ESP32/Arduino bootloaders, MAVLink radios) were STATUS_NOT_SUPPORTED. Any rate is
//!   now read back as is and set through termios; a driver that refuses a non-standard
//!   rate in termios (IOSerialFamily: FTDI, CDC-ACM, CP210x, CH34x) gets it through
//!   `IOSSIOSPEED`, Apple's call for custom rates, after the rest of the settings went in
//!   at a placeholder rate ([`vmm_serial_tcsetattr`], which every termios write of
//!   serial.c goes through, so later DCB changes keep the custom rate).
//! - **Modem lines on a port without them.** A pseudo-terminal (a virtual port: VMMate's
//!   tests, a TCP or Bluetooth bridge behind a pty) answers TIOCMGET/TIOCMSET with ENOTTY;
//!   Windows virtual ports report no lines and accept DTR/RTS changes. So
//!   `GetCommModemStatus` reports 0 and `EscapeCommFunction(SETDTR/CLRRTS/...)` succeeds
//!   there. A real UART's errors pass through unchanged.
//!
//! Entry points return 0 or an errno value (`vmm_serial_tcsetattr`: 0 or -1 with errno, as
//! `tcsetattr`). No allocation, no locks.

use core::ffi::c_void;

/// `_IOW('T', 2, speed_t)` from <IOKit/serial/ioss.h> (speed_t is 8 bytes on x86_64 and
/// arm64 Darwin).
const IOSSIOSPEED: libc::c_ulong = 0x8008_5402;
/// The rate the termios part of a custom-rate write carries (any named rate would do).
const PLACEHOLDER: libc::speed_t = 9600;

/// The rates Darwin's termios names (`B*` in <sys/termios.h>).
pub fn named_rate(rate: u64) -> bool {
    matches!(
        rate,
        0 | 50
            | 75
            | 110
            | 134
            | 150
            | 200
            | 300
            | 600
            | 1200
            | 1800
            | 2400
            | 4800
            | 7200
            | 9600
            | 14400
            | 19200
            | 28800
            | 38400
            | 57600
            | 76800
            | 115200
            | 230400
    )
}

fn errno() -> i32 {
    crate::host::errno()
}

fn set_errno(e: i32) {
    crate::host::set_errno(e);
}

/// `tcsetattr` for serial.c. A termios write whose speed the driver refuses (EINVAL) and
/// that is not a named rate is retried at a placeholder rate, then the real rate goes in
/// with `IOSSIOSPEED`. Returns 0, or -1 with errno set.
///
/// # Safety
/// `termios` points to a valid `struct termios`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_serial_tcsetattr(fd: i32, action: i32, termios: *const c_void) -> i32 {
    let t = termios.cast::<libc::termios>();
    // SAFETY: caller contract.
    if unsafe { libc::tcsetattr(fd, action, t) } == 0 {
        return 0;
    }
    let err = errno();
    // SAFETY: caller contract; termios is plain data.
    let mut copy = unsafe { core::ptr::read(t) };
    // SAFETY: copy is a valid termios.
    let rate = unsafe { libc::cfgetospeed(&copy) };
    if err != libc::EINVAL || named_rate(rate as u64) {
        set_errno(err);
        return -1;
    }
    // SAFETY: copy is a valid termios owned here.
    unsafe {
        libc::cfsetspeed(&mut copy, PLACEHOLDER);
        if libc::tcsetattr(fd, action, &copy) != 0 {
            return -1;
        }
        let r: libc::speed_t = rate;
        if libc::ioctl(fd, IOSSIOSPEED, &r) != 0 {
            return -1;
        }
    }
    0
}

/// The line speed in bit/s.
///
/// # Safety
/// `rate` is valid for a write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_serial_get_speed(fd: i32, rate: *mut u32) -> i32 {
    // SAFETY: zeroed termios is a valid out-buffer.
    let mut t: libc::termios = unsafe { core::mem::zeroed() };
    // SAFETY: t is writable.
    if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
        return errno();
    }
    // SAFETY: t is a valid termios.
    let s = unsafe { libc::cfgetospeed(&t) };
    // SAFETY: caller contract.
    unsafe { *rate = u32::try_from(s).unwrap_or(u32::MAX) };
    0
}

/// Set the line speed (input and output) to `rate` bit/s, any rate the driver accepts.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_serial_set_speed(fd: i32, rate: u32) -> i32 {
    // SAFETY: zeroed termios is a valid out-buffer.
    let mut t: libc::termios = unsafe { core::mem::zeroed() };
    // SAFETY: t is writable / a valid termios from here on.
    unsafe {
        if libc::tcgetattr(fd, &mut t) != 0 {
            return errno();
        }
        libc::cfsetspeed(&mut t, libc::speed_t::from(rate));
        if vmm_serial_tcsetattr(fd, libc::TCSANOW, (&raw const t).cast()) != 0 {
            return errno();
        }
    }
    0
}

/// The modem-line bits (`TIOCM_*`); a port without modem lines (ENOTTY, e.g. a pty)
/// reports none.
///
/// # Safety
/// `bits` is valid for a write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_serial_modem_get(fd: i32, bits: *mut u32) -> i32 {
    let mut m: libc::c_int = 0;
    // SAFETY: m is a valid int for TIOCMGET.
    let r = unsafe { libc::ioctl(fd, libc::TIOCMGET, &mut m) };
    let v = if r == 0 {
        m as u32
    } else if errno() == libc::ENOTTY {
        0
    } else {
        return errno();
    };
    // SAFETY: caller contract.
    unsafe { *bits = v };
    0
}

/// Clear then set modem-line bits (DTR, RTS). A port without modem lines (ENOTTY) accepts
/// the change as a no-op, like a Windows virtual port.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_serial_modem_set(fd: i32, clear: u32, set: u32) -> i32 {
    let mut m: libc::c_int = 0;
    // SAFETY: m is a valid int for TIOCMGET/TIOCMSET.
    unsafe {
        if libc::ioctl(fd, libc::TIOCMGET, &mut m) != 0 {
            return if errno() == libc::ENOTTY { 0 } else { errno() };
        }
        m = ((m as u32 & !clear) | set) as libc::c_int;
        if libc::ioctl(fd, libc::TIOCMSET, &m) != 0 {
            return if errno() == libc::ENOTTY { 0 } else { errno() };
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pty {
        master: i32,
        slave: i32,
    }

    impl Pty {
        fn open() -> Pty {
            let (mut m, mut s) = (-1, -1);
            // SAFETY: valid out-pointers; the rest may be null.
            let rc = unsafe {
                libc::openpty(
                    &mut m,
                    &mut s,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0);
            Pty {
                master: m,
                slave: s,
            }
        }
        fn speed(&self) -> u64 {
            // SAFETY: zeroed termios is a valid out-buffer.
            let mut t: libc::termios = unsafe { core::mem::zeroed() };
            // SAFETY: t writable.
            assert_eq!(unsafe { libc::tcgetattr(self.slave, &mut t) }, 0);
            // SAFETY: valid termios.
            unsafe { libc::cfgetospeed(&t) as u64 }
        }
    }

    impl Drop for Pty {
        fn drop(&mut self) {
            // SAFETY: our own fds.
            unsafe {
                libc::close(self.slave);
                libc::close(self.master);
            }
        }
    }

    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "Darwin's termios speeds are baud numbers (Linux's are B-constants); runs on the Mac"
    )]
    fn named_and_unnamed_rates_round_trip_on_a_pty() {
        let p = Pty::open();
        for rate in [
            2400u32, 9600, 19200, 115_200, 230_400, 250_000, 460_800, 921_600, 2_000_000,
        ] {
            assert_eq!(vmm_serial_set_speed(p.slave, rate), 0, "{rate}");
            assert_eq!(p.speed(), u64::from(rate), "termios sees {rate}");
            let mut got = 0u32;
            // SAFETY: got is writable.
            assert_eq!(unsafe { vmm_serial_get_speed(p.slave, &mut got) }, 0);
            assert_eq!(got, rate);
        }
        assert!(named_rate(230_400) && named_rate(7200) && !named_rate(460_800));
    }

    #[test]
    fn a_pty_has_no_modem_lines_and_accepts_dtr_rts_changes() {
        let p = Pty::open();
        let mut bits = 7u32;
        // SAFETY: bits writable.
        assert_eq!(unsafe { vmm_serial_modem_get(p.slave, &mut bits) }, 0);
        assert_eq!(bits, 0);
        assert_eq!(vmm_serial_modem_set(p.slave, 0, libc::TIOCM_DTR as u32), 0);
        assert_eq!(vmm_serial_modem_set(p.slave, libc::TIOCM_RTS as u32, 0), 0);
    }

    #[test]
    fn errors_other_than_enotty_pass_through() {
        let mut bits = 0u32;
        // SAFETY: bits writable; -1 is not an fd.
        assert_eq!(unsafe { vmm_serial_modem_get(-1, &mut bits) }, libc::EBADF);
        assert_eq!(vmm_serial_modem_set(-1, 0, 1), libc::EBADF);
        assert_eq!(vmm_serial_set_speed(-1, 9600), libc::EBADF);
        let mut r = 0u32;
        // SAFETY: r writable.
        assert_eq!(unsafe { vmm_serial_get_speed(-1, &mut r) }, libc::EBADF);
        // Not a tty (/dev/null: ENODEV from tcgetattr): an error for the speed calls (only
        // the modem-line calls treat ENOTTY as "no lines").
        let f = std::fs::File::open("/dev/null").unwrap();
        use std::os::fd::AsRawFd;
        assert_ne!(vmm_serial_set_speed(f.as_raw_fd(), 9600), 0);
    }

    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "Darwin's termios speeds are baud numbers (Linux's are B-constants); runs on the Mac"
    )]
    fn tcsetattr_passes_named_rates_and_errors_through() {
        let p = Pty::open();
        // SAFETY: zeroed termios is a valid out-buffer.
        let mut t: libc::termios = unsafe { core::mem::zeroed() };
        // SAFETY: valid fds and termios.
        unsafe {
            assert_eq!(libc::tcgetattr(p.slave, &mut t), 0);
            libc::cfsetspeed(&mut t, 57600);
            assert_eq!(
                vmm_serial_tcsetattr(p.slave, libc::TCSANOW, (&raw const t).cast()),
                0
            );
            assert_eq!(p.speed(), 57600);
            assert_eq!(
                vmm_serial_tcsetattr(-1, libc::TCSANOW, (&raw const t).cast()),
                -1
            );
            assert_eq!(crate::host::errno(), libc::EBADF);
        }
    }
}
