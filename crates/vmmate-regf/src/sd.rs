// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-regf/LICENSE)
//! The security descriptor of a new hive's root key. The general descriptor functions are in
//! sdparts.rs and are re-exported here.
//!
//! Owner and group are Administrators. The DACL has four entries, all "allow", and there is no SACL:
//!
//! | Who            | Rights         | On the root | Passed to subkeys |
//! |----------------|----------------|-------------|-------------------|
//! | Users          | KEY_READ       | yes         | yes               |
//! | Administrators | KEY_ALL_ACCESS | yes         | yes               |
//! | SYSTEM         | KEY_ALL_ACCESS | yes         | yes               |
//! | CREATOR OWNER  | KEY_ALL_ACCESS | no          | yes               |
//!
//! CREATOR OWNER is a placeholder: in a subkey's own entry it becomes the subkey's owner.
//!
//! The preferred order puts "deny" before "allow" and a key's own entries before inherited ones.
//! With "allow" entries of the key itself only, every order follows it.
//!
//! Sources:
//! - Wine, server/registry.c, function key_get_sd: owner, group, and the Users and Administrators
//!   entries. Copyright (C) 1999 Alexandre Julliard, LGPL-2.1-or-later. Only the choice of entries
//!   comes from there, no code. Unlike there, Users can read the root itself and Administrators'
//!   rights pass to subkeys.
//!   <https://github.com/wine-mirror/wine/blob/c1088b99d976bbd85cf2388fd55ead0113c75d29/server/registry.c>
//! - Full control for Administrators, SYSTEM and CREATOR OWNER: "Default Access Control Settings in
//!   Windows 2000", section "Default File System and Registry Permissions".
//!   <https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-2000-server/bb742509(v=technet.10)>
//! - The values of the rights: "Registry Key Security and Access Rights".
//!   <https://learn.microsoft.com/en-us/windows/win32/sysinfo/registry-key-security-and-access-rights>
//! - The SIDs: "Well-known SIDs".
//!   <https://learn.microsoft.com/en-us/windows/win32/secauthz/well-known-sids>
//! - What a subkey inherits: "ACE Inheritance Rules".
//!   <https://learn.microsoft.com/en-us/windows/win32/secauthz/ace-inheritance-rules>
//! - "Order of ACEs in a DACL".
//!   <https://learn.microsoft.com/en-us/windows/win32/secauthz/order-of-aces-in-a-dacl>

pub use crate::sdparts::*;
use crate::sdparts::{CONTAINER_INHERIT_ACE, INHERIT_ONLY_ACE, acl_from};

const READ_CONTROL: u32 = 0x0002_0000;
/// DELETE, READ_CONTROL, WRITE_DAC and WRITE_OWNER.
const STANDARD_RIGHTS_REQUIRED: u32 = 0x000f_0000;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const KEY_CREATE_SUB_KEY: u32 = 0x0004;
const KEY_ENUMERATE_SUB_KEYS: u32 = 0x0008;
const KEY_NOTIFY: u32 = 0x0010;
const KEY_CREATE_LINK: u32 = 0x0020;
const KEY_READ: u32 = READ_CONTROL | KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS | KEY_NOTIFY;
const KEY_ALL_ACCESS: u32 = STANDARD_RIGHTS_REQUIRED
    | KEY_QUERY_VALUE
    | KEY_SET_VALUE
    | KEY_CREATE_SUB_KEY
    | KEY_ENUMERATE_SUB_KEYS
    | KEY_NOTIFY
    | KEY_CREATE_LINK;

const ACL_REVISION: u8 = 2;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

/// A well-known SID: its identifier authority and its sub-authorities.
#[derive(Clone, Copy)]
struct Sid(u8, &'static [u32]);

const SECURITY_CREATOR_SID_AUTHORITY: u8 = 3;
const SECURITY_NT_AUTHORITY: u8 = 5;
const SECURITY_CREATOR_OWNER_RID: u32 = 0;
const SECURITY_LOCAL_SYSTEM_RID: u32 = 18;
const SECURITY_BUILTIN_DOMAIN_RID: u32 = 32;
const DOMAIN_ALIAS_RID_ADMINS: u32 = 544;
const DOMAIN_ALIAS_RID_USERS: u32 = 545;

const CREATOR_OWNER: Sid = Sid(
    SECURITY_CREATOR_SID_AUTHORITY,
    &[SECURITY_CREATOR_OWNER_RID],
);
const SYSTEM: Sid = Sid(SECURITY_NT_AUTHORITY, &[SECURITY_LOCAL_SYSTEM_RID]);
const ADMINISTRATORS: Sid = Sid(
    SECURITY_NT_AUTHORITY,
    &[SECURITY_BUILTIN_DOMAIN_RID, DOMAIN_ALIAS_RID_ADMINS],
);
const USERS: Sid = Sid(
    SECURITY_NT_AUTHORITY,
    &[SECURITY_BUILTIN_DOMAIN_RID, DOMAIN_ALIAS_RID_USERS],
);

impl Sid {
    fn bytes(self) -> Vec<u8> {
        const SID_REVISION: u8 = 1;
        let Self(authority, subs) = self;
        let mut b = vec![SID_REVISION, subs.len() as u8, 0, 0, 0, 0, 0, authority];
        for s in subs {
            b.extend_from_slice(&s.to_le_bytes());
        }
        b
    }
}

/// One "allow" entry of a DACL.
#[derive(Clone, Copy)]
struct Allow {
    who: Sid,
    rights: u32,
    flags: u8,
}

impl Allow {
    fn bytes(self) -> Vec<u8> {
        let sid = self.who.bytes();
        let size = (8 + sid.len()) as u16;
        let mut b = vec![ACCESS_ALLOWED_ACE_TYPE, self.flags];
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&self.rights.to_le_bytes());
        b.extend_from_slice(&sid);
        b
    }
}

const ROOT_DACL: [Allow; 4] = [
    Allow {
        who: USERS,
        rights: KEY_READ,
        flags: CONTAINER_INHERIT_ACE,
    },
    Allow {
        who: ADMINISTRATORS,
        rights: KEY_ALL_ACCESS,
        flags: CONTAINER_INHERIT_ACE,
    },
    Allow {
        who: SYSTEM,
        rights: KEY_ALL_ACCESS,
        flags: CONTAINER_INHERIT_ACE,
    },
    Allow {
        who: CREATOR_OWNER,
        rights: KEY_ALL_ACCESS,
        flags: CONTAINER_INHERIT_ACE | INHERIT_ONLY_ACE,
    },
];

/// The self-relative descriptor of a new hive's root key (see the file's header).
#[must_use]
pub fn default_root_sd() -> Vec<u8> {
    descriptor(&ROOT_DACL)
}

fn descriptor(entries: &[Allow]) -> Vec<u8> {
    let aces: Vec<Vec<u8>> = entries.iter().map(|e| e.bytes()).collect();
    build(&Parts {
        control: 0,
        owner: Some(ADMINISTRATORS.bytes()),
        group: Some(ADMINISTRATORS.bytes()),
        sacl: None,
        // Some: the few entries are far below an ACL's 64 KB
        dacl: acl_from(ACL_REVISION, &aces),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hive::{Hive, ROOT};
    use crate::regf::Le;
    use crate::sdparts::INHERITED_ACE;

    // written out here, so a wrong constant above shows
    const READ: u32 = 0x0002_0019;
    const WRITE: u32 = 0x0002_0006;
    const FULL: u32 = 0x000f_003f;
    const S_USERS: &str = "S-1-5-32-545";
    const S_ADMINS: &str = "S-1-5-32-544";
    const S_SYSTEM: &str = "S-1-5-18";
    const S_CREATOR_OWNER: &str = "S-1-3-0";
    const S_SOMEONE: &str = "S-1-5-21-1-2-3-1001";

    fn sid_text(b: &[u8]) -> String {
        assert_eq!(sid_len(b), Some(b.len()));
        let mut s = format!("S-{}-{}", b[0], b[7]);
        for i in 0..usize::from(b[1]) {
            s += &format!("-{}", b.u32_at(8 + 4 * i).expect("sub-authority"));
        }
        s
    }

    /// The (type, flags, rights, SID) of every entry of a descriptor's DACL.
    fn entries(sd: &[u8]) -> Vec<(u8, u8, u32, String)> {
        let acl = parse(sd).expect("valid").dacl.expect("a DACL");
        let mut o = 8;
        (0..acl.u16_at(4).expect("count"))
            .map(|_| {
                let size = usize::from(acl.u16_at(o + 2).expect("size"));
                let ace = &acl[o..o + size];
                o += size;
                let rights = ace.u32_at(4).expect("rights");
                (ace[0], ace[1], rights, sid_text(&ace[8..]))
            })
            .collect()
    }

    /// Whether a person with these SIDs gets all of `wanted` on the key itself.
    fn allows(sd: &[u8], sids: &[&str], wanted: u32) -> bool {
        let mut left = wanted;
        for (ty, flags, rights, sid) in entries(sd) {
            if flags & INHERIT_ONLY_ACE == 0 && sids.contains(&sid.as_str()) {
                assert_eq!(ty, ACCESS_ALLOWED_ACE_TYPE);
                left &= !rights;
            }
        }
        left == 0
    }

    /// Users read and change nothing; Administrators and SYSTEM can do everything.
    fn rights_are_right(sd: &[u8]) -> bool {
        let users_change = (0..32)
            .map(|bit| 1 << bit)
            .filter(|bit| bit & READ == 0)
            .any(|bit| allows(sd, &[S_USERS], bit));
        allows(sd, &[S_USERS], READ)
            && !users_change
            && !allows(sd, &[S_SOMEONE], 1)
            && [S_ADMINS, S_SYSTEM]
                .iter()
                .all(|who| allows(sd, &[who], READ | WRITE | FULL))
    }

    #[test]
    fn default_root_is_what_the_header_says() {
        let sd = default_root_sd();
        assert_eq!(canonical(&sd).as_ref(), Some(&sd));
        assert_eq!(sd.u16_at(2), Some(SE_SELF_RELATIVE | SE_DACL_PRESENT));
        let p = parse(&sd).expect("valid");
        assert_eq!(p.owner.as_deref().map(sid_text).as_deref(), Some(S_ADMINS));
        assert_eq!(p.group.as_deref().map(sid_text).as_deref(), Some(S_ADMINS));
        assert_eq!(p.sacl, None);
        assert_eq!(p.dacl.expect("a DACL")[0], 2, "ACL revision");
        assert_eq!(
            entries(&sd),
            [
                (0, 0x02, READ, S_USERS.into()),
                (0, 0x02, FULL, S_ADMINS.into()),
                (0, 0x02, FULL, S_SYSTEM.into()),
                (0, 0x02 | 0x08, FULL, S_CREATOR_OWNER.into()),
            ]
        );
    }

    #[test]
    fn users_read_and_administrators_do_everything() {
        assert!(rights_are_right(&default_root_sd()));
        // the check notices Users with more than reading, and Administrators with less than all
        for right in [KEY_SET_VALUE, KEY_CREATE_SUB_KEY, KEY_ALL_ACCESS] {
            let mut dacl = ROOT_DACL;
            dacl[0].rights |= right;
            assert!(!rights_are_right(&descriptor(&dacl)), "{right:#x}");
        }
        let mut dacl = ROOT_DACL;
        dacl[1].rights = KEY_READ;
        assert!(!rights_are_right(&descriptor(&dacl)));
    }

    #[test]
    fn subkeys_inherit_the_rights() {
        let mut h = Hive::new();
        let path: Vec<u16> = "a\\b\\c".encode_utf16().collect();
        let (mut k, _) = h.create(ROOT, &path, None, None, false).expect("create");
        let (own, ci, io) = (INHERITED_ACE, CONTAINER_INHERIT_ACE, INHERIT_ONLY_ACE);
        // the same at every depth
        while k != ROOT {
            let sd = h.security(k, 0xf).expect("descriptor");
            assert!(rights_are_right(&sd));
            assert_eq!(
                entries(&sd),
                [
                    (0, own | ci, READ, S_USERS.into()),
                    (0, own | ci, FULL, S_ADMINS.into()),
                    (0, own | ci, FULL, S_SYSTEM.into()),
                    // CREATOR OWNER: this key's owner, then the placeholder for its subkeys
                    (0, own, FULL, S_ADMINS.into()),
                    (0, own | ci | io, FULL, S_CREATOR_OWNER.into()),
                ]
            );
            k = h.key(k).parent;
        }
    }

    #[test]
    fn a_subkeys_owner_gets_full_control_of_it() {
        let someone = Sid(SECURITY_NT_AUTHORITY, &[21, 1, 2, 3, 1001]);
        let creator = Parts {
            owner: Some(someone.bytes()),
            ..Parts::default()
        };
        let sd = inherit(&default_root_sd(), Some(&creator)).expect("fits");
        assert!(allows(&sd, &[S_SOMEONE], FULL));
        assert!(!allows(&sd, &[S_USERS], KEY_SET_VALUE));
        // not of the keys below it that Administrators own
        let creator = Parts {
            owner: Some(ADMINISTRATORS.bytes()),
            ..Parts::default()
        };
        let below = inherit(&sd, Some(&creator)).expect("fits");
        assert!(!allows(&below, &[S_SOMEONE], KEY_SET_VALUE));
    }
}
