//! vmmate-marta: Windows' MARTA rule for setting a registry key's security through a handle, asked by
//! advapi32's SetSecurityInfo glue (engine/patches-lane, `VMMATE_MARTA=1`) when
//! NtSetSecurityObject on the caller's handle returned STATUS_ACCESS_DENIED
//! (docs/designs/com-install-compat.md).
//!
//! Windows' ntmarta.dll does not write a key's descriptor through the handle it is given: its registry
//! provider reopens the key from the handle (`MartaReopenRegistryKeyContext`) with the access the
//! security information needs (`MartaGetRegistryKeyDesiredAccess`, the rule of
//! `SetSecurityAccessMask`). So a key opened with `KEY_WRITE` (no WRITE_DAC) can have its DACL
//! written by a caller whom the key's own descriptor grants WRITE_DAC; Chromium's updater relies on it
//! (`CreateClientStateMedium`). Wine writes through the handle and fails with ACCESS_DENIED.
//!
//! The reopen is an ordinary open relative to the handle with an empty name, so the server runs its
//! access check against the key's descriptor and the caller's token: nothing is granted that the
//! caller could not get by opening the key itself. `KEY_WOW64_64KEY` keeps a WoW64 caller on the same
//! key object (an open without it may be redirected to a `Wow6432Node` child).

/// SECURITY_INFORMATION bits (winnt.h).
pub const OWNER_SECURITY_INFORMATION: u32 = 0x1;
pub const GROUP_SECURITY_INFORMATION: u32 = 0x2;
pub const DACL_SECURITY_INFORMATION: u32 = 0x4;
pub const SACL_SECURITY_INFORMATION: u32 = 0x8;
pub const LABEL_SECURITY_INFORMATION: u32 = 0x10;
pub const ATTRIBUTE_SECURITY_INFORMATION: u32 = 0x20;
pub const SCOPE_SECURITY_INFORMATION: u32 = 0x40;
pub const PROCESS_TRUST_LABEL_SECURITY_INFORMATION: u32 = 0x80;
pub const BACKUP_SECURITY_INFORMATION: u32 = 0x1_0000;

/// Access rights (winnt.h).
pub const WRITE_DAC: u32 = 0x0004_0000;
pub const WRITE_OWNER: u32 = 0x0008_0000;
pub const ACCESS_SYSTEM_SECURITY: u32 = 0x0100_0000;
pub const KEY_WOW64_64KEY: u32 = 0x0100;

/// The ABI version the glue checks (`vmmate_marta_version`).
pub const ABI_VERSION: u32 = 1;

/// `SetSecurityAccessMask` (Windows, documented): the access needed to set `info`. The protection
/// flags (`PROTECTED_*`, `UNPROTECTED_*`) need nothing of their own.
#[must_use]
pub fn access_for(info: u32) -> u32 {
    let mut a = 0;
    if info & (OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION)
        != 0
    {
        a |= WRITE_OWNER;
    }
    if info
        & (DACL_SECURITY_INFORMATION
            | ATTRIBUTE_SECURITY_INFORMATION
            | SCOPE_SECURITY_INFORMATION
            | PROCESS_TRUST_LABEL_SECURITY_INFORMATION)
        != 0
    {
        a |= WRITE_DAC;
    }
    if info & SACL_SECURITY_INFORMATION != 0 {
        a |= ACCESS_SYSTEM_SECURITY;
    }
    if info & BACKUP_SECURITY_INFORMATION != 0 {
        a |= WRITE_DAC | WRITE_OWNER | ACCESS_SYSTEM_SECURITY;
    }
    a
}

/// The access the reopen asks for, or None when `info` needs none (nothing to reopen for).
#[must_use]
pub fn reopen_access(info: u32) -> Option<u32> {
    let a = access_for(info);
    (a != 0).then_some(a | KEY_WOW64_64KEY)
}

#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_follows_set_security_access_mask() {
        assert_eq!(access_for(0), 0);
        assert_eq!(access_for(DACL_SECURITY_INFORMATION), WRITE_DAC);
        assert_eq!(access_for(OWNER_SECURITY_INFORMATION), WRITE_OWNER);
        assert_eq!(access_for(GROUP_SECURITY_INFORMATION), WRITE_OWNER);
        assert_eq!(access_for(LABEL_SECURITY_INFORMATION), WRITE_OWNER);
        assert_eq!(
            access_for(SACL_SECURITY_INFORMATION),
            ACCESS_SYSTEM_SECURITY
        );
        assert_eq!(access_for(ATTRIBUTE_SECURITY_INFORMATION), WRITE_DAC);
        assert_eq!(access_for(SCOPE_SECURITY_INFORMATION), WRITE_DAC);
        assert_eq!(
            access_for(PROCESS_TRUST_LABEL_SECURITY_INFORMATION),
            WRITE_DAC
        );
        assert_eq!(
            access_for(BACKUP_SECURITY_INFORMATION),
            WRITE_DAC | WRITE_OWNER | ACCESS_SYSTEM_SECURITY
        );
        assert_eq!(
            access_for(OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION),
            WRITE_OWNER | WRITE_DAC
        );
        // PROTECTED_DACL / UNPROTECTED_SACL ... alone: nothing
        assert_eq!(
            access_for(0x8000_0000 | 0x4000_0000 | 0x2000_0000 | 0x1000_0000),
            0
        );
    }

    #[test]
    fn reopen_keeps_the_64_bit_view_and_never_asks_for_nothing() {
        assert_eq!(reopen_access(0), None);
        assert_eq!(reopen_access(0x8000_0000), None);
        assert_eq!(
            reopen_access(DACL_SECURITY_INFORMATION),
            Some(WRITE_DAC | KEY_WOW64_64KEY)
        );
        // never more than the rights the information needs (no KEY_ALL_ACCESS, no MAXIMUM_ALLOWED)
        for bit in 0..32 {
            let a = reopen_access(1 << bit).unwrap_or(0);
            assert_eq!(
                a & !(WRITE_DAC | WRITE_OWNER | ACCESS_SYSTEM_SECURITY | KEY_WOW64_64KEY),
                0,
                "bit {bit}"
            );
        }
    }
}
