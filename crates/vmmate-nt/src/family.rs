// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The kernel families of docs/designs/own-runtime.md §2 (the census split). Each served system
//! call belongs to one; `VMMATE_NT_<KEY>=0` sends a whole family back to Wine and
//! `VMMATE_NT_VERIFY=<KEY>` verifies it. The keys are the env-variable suffixes.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Family {
    /// file I/O + path + devices (K4)
    File = 0,
    /// sections + image mapping (K5)
    Section,
    /// virtual memory (K0)
    Vm,
    /// waits + delays (K3)
    Wait,
    /// sync objects + timers (K3)
    Sync,
    /// exceptions, APCs, context, callbacks (K6)
    Exc,
    /// process + thread lifecycle (K5)
    Proc,
    /// handles, objects, security (K2)
    Obj,
    /// time, system info, NLS, atoms (K1 first entries, then K8)
    Time,
    /// message queue + input + hooks (K7)
    Queue,
    /// window manager (K7)
    Wm,
    /// GDI + fonts
    Gdi,
    /// registry
    Reg,
    /// network (AFD sockets)
    Net,
}

pub const ALL: [Family; 14] = [
    Family::File,
    Family::Section,
    Family::Vm,
    Family::Wait,
    Family::Sync,
    Family::Exc,
    Family::Proc,
    Family::Obj,
    Family::Time,
    Family::Queue,
    Family::Wm,
    Family::Gdi,
    Family::Reg,
    Family::Net,
];

impl Family {
    /// The env-variable suffix: `VMMATE_NT_<key>`.
    pub const fn key(self) -> &'static str {
        match self {
            Family::File => "FILE",
            Family::Section => "SECTION",
            Family::Vm => "VM",
            Family::Wait => "WAIT",
            Family::Sync => "SYNC",
            Family::Exc => "EXC",
            Family::Proc => "PROC",
            Family::Obj => "OBJ",
            Family::Time => "TIME",
            Family::Queue => "QUEUE",
            Family::Wm => "WM",
            Family::Gdi => "GDI",
            Family::Reg => "REG",
            Family::Net => "NET",
        }
    }

    pub const fn bit(self) -> u32 {
        1 << self as u8
    }

    /// Case-insensitive lookup of a key.
    pub fn from_key(s: &[u8]) -> Option<Family> {
        ALL.iter()
            .copied()
            .find(|f| f.key().as_bytes().eq_ignore_ascii_case(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        for f in ALL {
            assert_eq!(Family::from_key(f.key().as_bytes()), Some(f));
            assert_eq!(Family::from_key(f.key().to_lowercase().as_bytes()), Some(f));
        }
        assert_eq!(Family::from_key(b"NOPE"), None);
        let mut bits = 0;
        for f in ALL {
            assert_eq!(bits & f.bit(), 0);
            bits |= f.bit();
        }
    }
}
