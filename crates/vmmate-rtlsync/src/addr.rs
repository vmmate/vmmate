// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! `RtlWaitOnAddress`, `RtlWakeAddressSingle`, `RtlWakeAddressAll` on the process hub.

use crate::STATUS_INVALID_PARAMETER;
use crate::hub::HUB;
use crate::os::Os;

/// Whether the `size` bytes at `addr` equal those at `cmp` (a volatile read of each, no alignment
/// needed, as Wine's plain reads).
///
/// # Safety
/// Both are readable for `size` (1, 2, 4 or 8) bytes.
pub(crate) unsafe fn same(addr: *const u8, cmp: *const u8, size: usize) -> bool {
    // SAFETY: caller contract; [u8; N] has alignment 1.
    unsafe {
        match size {
            1 => core::ptr::read_volatile(addr) == core::ptr::read_volatile(cmp),
            2 => {
                core::ptr::read_volatile(addr as *const [u8; 2])
                    == core::ptr::read_volatile(cmp as *const [u8; 2])
            }
            4 => {
                core::ptr::read_volatile(addr as *const [u8; 4])
                    == core::ptr::read_volatile(cmp as *const [u8; 4])
            }
            8 => {
                core::ptr::read_volatile(addr as *const [u8; 8])
                    == core::ptr::read_volatile(cmp as *const [u8; 8])
            }
            _ => false,
        }
    }
}

/// `RtlWaitOnAddress(addr, cmp, size, timeout)`: `STATUS_SUCCESS` (the value differed, a wake, or a
/// spurious alert, as Wine), `STATUS_TIMEOUT`, or `STATUS_INVALID_PARAMETER` for a size other than 1, 2, 4
/// or 8.
///
/// # Safety
/// `addr` and `cmp` readable for `size` bytes; `timeout` null or readable.
pub unsafe fn wait<O: Os>(
    os: &O,
    addr: *const u8,
    cmp: *const u8,
    size: usize,
    timeout: *const i64,
) -> u32 {
    // SAFETY: caller contract.
    unsafe { wait_with(os, addr, cmp, size, timeout, true) }
}

/// [`wait`], spinning before the sleep only when `spin` ([`HUB`]'s `park_with`).
///
/// # Safety
/// As [`wait`].
pub(crate) unsafe fn wait_with<O: Os>(
    os: &O,
    addr: *const u8,
    cmp: *const u8,
    size: usize,
    timeout: *const i64,
    spin: bool,
) -> u32 {
    if !matches!(size, 1 | 2 | 4 | 8) {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: caller contract.
    unsafe { HUB.park_with(os, addr as usize, || same(addr, cmp, size), timeout, spin) }
}

/// `RtlWakeAddressSingle(addr)` (a null address is ignored).
pub fn wake_one<O: Os>(os: &O, addr: *const u8) {
    if !addr.is_null() {
        HUB.unpark_one(os, addr as usize);
    }
}

/// `RtlWakeAddressAll(addr)` (a null address is ignored).
pub fn wake_all<O: Os>(os: &O, addr: *const u8) {
    if !addr.is_null() {
        HUB.unpark_all(os, addr as usize);
    }
}

/// Waits while the 4-byte word at `addr` holds `value` (the internal waits of the families).
///
/// # Safety
/// `addr` readable for 4 bytes; `timeout` null or readable.
pub(crate) unsafe fn wait_u32<O: Os>(
    os: &O,
    addr: *const u8,
    value: u32,
    timeout: *const i64,
) -> u32 {
    // SAFETY: caller contract.
    unsafe { wait_u32_with(os, addr, value, timeout, true) }
}

/// [`wait_u32`], spinning before the sleep only when `spin` ([`HUB`]'s `park_with`).
///
/// # Safety
/// As [`wait_u32`].
pub(crate) unsafe fn wait_u32_with<O: Os>(
    os: &O,
    addr: *const u8,
    value: u32,
    timeout: *const i64,
    spin: bool,
) -> u32 {
    let v = value.to_ne_bytes();
    let cmp = v.as_ptr();
    // SAFETY: caller contract; `v` lives for the call.
    unsafe { HUB.park_with(os, addr as usize, || same(addr, cmp, 4), timeout, spin) }
}
