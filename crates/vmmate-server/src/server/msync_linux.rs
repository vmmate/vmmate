// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! msync on the Linux test host: the wineserver's msync is a Mach port (msync.rs), which Linux
//! has not, so there is never a port to connect to and the server starts without one, as on a Mac
//! whose wineserver runs with msync off.

pub struct Msync;

impl Msync {
    /// Never found on Linux.
    pub fn connect(_name: &str, _pagesize: usize) -> Option<Msync> {
        None
    }

    /// `msync_set_event_obj` (never reached: no `Msync` exists on Linux).
    pub fn set_event(&mut self, _idx: u32) {}

    /// `msync_reset_event_obj` (never reached).
    pub fn reset_event(&mut self, _idx: u32) {}
}
