// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Security descriptors in the wineserver's wire format and the access check, ported from
//! Wine's `server/token.c` (`sd_is_valid`, `acl_is_valid`, `token_access_check`,
//! `token_sid_present`, `extract_security_labels`, `replace_security_labels`) and
//! `server/object.c` (`set_sd_defaults_from_token`).
//!
//! Format: `struct security_descriptor { u32 control, owner_len, group_len, sacl_len,
//! dacl_len }` followed by the owner SID, group SID, SACL and DACL. A SID is `{ u8 revision,
//! u8 sub_count, u8 id_auth[6], u32 sub_auth[sub_count] }`, an ACL `{ u8 revision, u8 pad,
//! u16 size, u16 count, u16 pad }` followed by ACEs `{ u8 type, u8 flags, u16 size, u32 mask,
//! SID }`.

use crate::proto::get32;

pub const SD_HEADER: usize = 20;
pub const MAX_ACL_LEN: usize = 65535;

pub const SE_DACL_PRESENT: u32 = 0x0004;
pub const SE_SACL_PRESENT: u32 = 0x0010;
pub const SE_SELF_RELATIVE: u32 = 0x8000;

pub const OWNER_SECURITY_INFORMATION: u32 = 0x1;
pub const GROUP_SECURITY_INFORMATION: u32 = 0x2;
pub const DACL_SECURITY_INFORMATION: u32 = 0x4;
pub const SACL_SECURITY_INFORMATION: u32 = 0x8;
pub const LABEL_SECURITY_INFORMATION: u32 = 0x10;

pub const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
pub const ACCESS_DENIED_ACE_TYPE: u8 = 1;
pub const SYSTEM_AUDIT_ACE_TYPE: u8 = 2;
pub const SYSTEM_ALARM_ACE_TYPE: u8 = 3;
pub const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;
pub const INHERIT_ONLY_ACE: u8 = 0x08;
pub const CONTAINER_INHERIT_ACE: u8 = 0x02;
pub const ACL_REVISION: u8 = 2;

pub const SE_GROUP_ENABLED: u32 = 0x4;
pub const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x10;
pub const SE_PRIVILEGE_ENABLED: u32 = 0x2;

pub const GENERIC_READ: u32 = 0x8000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const GENERIC_EXECUTE: u32 = 0x2000_0000;
pub const GENERIC_ALL: u32 = 0x1000_0000;
pub const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
pub const ACCESS_SYSTEM_SECURITY: u32 = 0x0100_0000;
pub const STANDARD_RIGHTS_REQUIRED: u32 = 0x000f_0000;
pub const SYNCHRONIZE: u32 = 0x0010_0000;
pub const READ_CONTROL: u32 = 0x0002_0000;
pub const WRITE_DAC: u32 = 0x0004_0000;
pub const WRITE_OWNER: u32 = 0x0008_0000;
pub const DELETE: u32 = 0x0001_0000;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_ACCESS_DENIED: u32 = 0xc000_0022;
pub const STATUS_PRIVILEGE_NOT_HELD: u32 = 0xc000_0061;
pub const STATUS_GENERIC_NOT_MAPPED: u32 = 0xc000_00e6;
pub const STATUS_INVALID_SECURITY_DESCR: u32 = 0xc000_0079;
pub const STATUS_INVALID_ACL: u32 = 0xc000_0077;

/// SeSecurityPrivilege, SeBackupPrivilege, SeRestorePrivilege (LUID low parts).
pub const SE_SECURITY_PRIVILEGE: u32 = 8;
pub const SE_BACKUP_PRIVILEGE: u32 = 17;
pub const SE_RESTORE_PRIVILEGE: u32 = 18;

#[derive(Clone, Copy, Debug)]
pub struct GenericMap {
    pub read: u32,
    pub write: u32,
    pub exec: u32,
    pub all: u32,
}

/// `map_access` (server/object.h).
pub fn map_access(mut access: u32, m: &GenericMap) -> u32 {
    if access & GENERIC_READ != 0 {
        access |= m.read;
    }
    if access & GENERIC_WRITE != 0 {
        access |= m.write;
    }
    if access & GENERIC_EXECUTE != 0 {
        access |= m.exec;
    }
    if access & GENERIC_ALL != 0 {
        access |= m.all;
    }
    access & !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL)
}

/// The caller's token, as the bridge describes it (proto.rs TOKEN_* records).
#[derive(Clone, Debug, Default)]
pub struct Token {
    pub user: Vec<u8>,
    pub owner: Vec<u8>,
    pub primary_group: Vec<u8>,
    pub default_dacl: Option<Vec<u8>>,
    /// (attributes, SID)
    pub groups: Vec<(u32, Vec<u8>)>,
    /// (luid low, luid high, attributes)
    pub privs: Vec<(u32, u32, u32)>,
}

impl Token {
    /// Parse a token description; `None` when malformed.
    pub fn parse(b: &[u8]) -> Option<Token> {
        use crate::proto::*;
        let mut t = Token::default();
        let mut off = 0usize;
        while off < b.len() {
            let kind = get32(b, off)?;
            let len = get32(b, off + 4)? as usize;
            let body = b.get(off + 8..off.checked_add(8)?.checked_add(len)?)?;
            match kind {
                TOKEN_USER => t.user = sid_bytes(body)?.to_vec(),
                TOKEN_OWNER => t.owner = sid_bytes(body)?.to_vec(),
                TOKEN_PRIMARY_GROUP => t.primary_group = sid_bytes(body)?.to_vec(),
                TOKEN_DEFAULT_DACL => {
                    if acl_is_valid(body) {
                        t.default_dacl = Some(body[..acl_size(body)?.min(body.len())].to_vec());
                    }
                }
                TOKEN_GROUP => {
                    let attrs = get32(body, 0)?;
                    t.groups.push((attrs, sid_bytes(body.get(4..)?)?.to_vec()));
                }
                TOKEN_PRIV => t
                    .privs
                    .push((get32(body, 0)?, get32(body, 4)?, get32(body, 8)?)),
                _ => {}
            }
            off += 8 + ((len + 3) & !3);
        }
        if t.user.is_empty() {
            return None;
        }
        Some(t)
    }

    /// `token_sid_present`.
    pub fn sid_present(&self, sid: &[u8], deny: bool) -> bool {
        if equal_sid(&self.user, sid) {
            return true;
        }
        self.groups.iter().any(|(attrs, g)| {
            attrs & SE_GROUP_ENABLED != 0
                && (deny || attrs & SE_GROUP_USE_FOR_DENY_ONLY == 0)
                && equal_sid(g, sid)
        })
    }

    /// `token_check_privileges(token, TRUE, &priv, 1, NULL)` for one privilege.
    pub fn has_privilege(&self, luid_low: u32) -> bool {
        self.privs
            .iter()
            .any(|&(lo, hi, attrs)| lo == luid_low && hi == 0 && attrs & SE_PRIVILEGE_ENABLED != 0)
    }
}

/// The SID at the start of `b` (exactly its length), if well formed.
pub fn sid_bytes(b: &[u8]) -> Option<&[u8]> {
    let n = *b.get(1)? as usize;
    b.get(..8 + 4 * n)
}

pub fn sid_len(b: &[u8]) -> usize {
    8 + 4 * b.get(1).copied().unwrap_or(0) as usize
}

/// `sid_valid_size`.
pub fn sid_valid_size(sid: &[u8], size: usize) -> bool {
    size >= 8 && sid.len() >= 2 && size >= sid_len(sid)
}

/// `equal_sid`.
pub fn equal_sid(a: &[u8], b: &[u8]) -> bool {
    a.len() >= 2
        && b.len() >= 2
        && a[1] == b[1]
        && a.get(..sid_len(a)).is_some()
        && a.get(..sid_len(a)) == b.get(..sid_len(a))
}

fn acl_size(acl: &[u8]) -> Option<usize> {
    Some(u16::from_le_bytes([*acl.get(2)?, *acl.get(3)?]) as usize)
}
fn acl_count(acl: &[u8]) -> usize {
    acl.get(4..6)
        .map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
        .unwrap_or(0)
}

/// The ACEs of an ACL: (offset, type, flags, size, mask) of each, stopping at the first that
/// does not fit (callers validated the ACL with `acl_is_valid` first).
pub fn aces(acl: &[u8]) -> impl Iterator<Item = (usize, u8, u8, usize, u32)> + '_ {
    let count = acl_count(acl);
    let mut off = 8usize;
    let mut i = 0usize;
    core::iter::from_fn(move || {
        if i >= count {
            return None;
        }
        let ty = *acl.get(off)?;
        let fl = *acl.get(off + 1)?;
        let sz = u16::from_le_bytes([*acl.get(off + 2)?, *acl.get(off + 3)?]) as usize;
        let mask = get32(acl, off + 4)?;
        if sz < 8 {
            return None;
        }
        let r = (off, ty, fl, sz, mask);
        off += sz;
        i += 1;
        Some(r)
    })
}

/// `acl_is_valid(acl, size)`: `acl` is the ACL's bytes (at least `size` long).
pub fn acl_is_valid(acl: &[u8]) -> bool {
    let size = acl.len();
    if size < 8 {
        return false;
    }
    let mut left = size.min(MAX_ACL_LEN) - 8;
    let count = acl_count(acl);
    let mut off = 8usize;
    for _ in 0..count {
        let Some(sz) = acl
            .get(off + 2..off + 4)
            .map(|s| u16::from_le_bytes([s[0], s[1]]) as usize)
        else {
            return false;
        };
        if left < 8 || left < sz || sz < 8 {
            return false;
        }
        left -= sz;
        match acl[off] {
            ACCESS_DENIED_ACE_TYPE
            | ACCESS_ALLOWED_ACE_TYPE
            | SYSTEM_AUDIT_ACE_TYPE
            | SYSTEM_ALARM_ACE_TYPE
            | SYSTEM_MANDATORY_LABEL_ACE_TYPE => {}
            _ => return false,
        }
        let Some(sid) = acl.get(off + 8..off + sz) else {
            return false;
        };
        if !sid_valid_size(sid, sz - 8) {
            return false;
        }
        off += sz;
    }
    true
}

/// A parsed view of a security descriptor (`sd` must have passed `sd_is_valid`).
#[allow(
    dead_code,
    reason = "the parsed descriptor in full; some callers read only part of it"
)]
pub struct Sd<'a> {
    pub control: u32,
    pub owner: Option<&'a [u8]>,
    pub group: Option<&'a [u8]>,
    pub sacl: Option<&'a [u8]>,
    pub dacl: Option<&'a [u8]>,
    pub owner_len: usize,
    pub group_len: usize,
    pub sacl_len: usize,
    pub dacl_len: usize,
}

impl<'a> Sd<'a> {
    pub fn parse(sd: &'a [u8]) -> Option<Sd<'a>> {
        let control = get32(sd, 0)?;
        let ol = get32(sd, 4)? as usize;
        let gl = get32(sd, 8)? as usize;
        let sl = get32(sd, 12)? as usize;
        let dl = get32(sd, 16)? as usize;
        let mut off = SD_HEADER;
        let mut take = |len: usize| -> Option<Option<&'a [u8]>> {
            let s = sd.get(off..off.checked_add(len)?)?;
            off += len;
            Some(if len > 0 { Some(s) } else { None })
        };
        let owner = take(ol)?;
        let group = take(gl)?;
        let sacl = take(sl)?;
        let dacl = take(dl)?;
        Some(Sd {
            control,
            owner,
            group,
            sacl,
            dacl,
            owner_len: ol,
            group_len: gl,
            sacl_len: sl,
            dacl_len: dl,
        })
    }
    pub fn dacl_present(&self) -> bool {
        self.control & SE_DACL_PRESENT != 0
    }
    pub fn sacl_present(&self) -> bool {
        self.control & SE_SACL_PRESENT != 0
    }
}

/// `sd_is_valid(sd, size)`.
pub fn sd_is_valid(sd: &[u8]) -> bool {
    let size = sd.len();
    let mut offset = SD_HEADER;
    if size < offset {
        return false;
    }
    let lens = [
        get32(sd, 4).unwrap_or(0) as usize,
        get32(sd, 8).unwrap_or(0) as usize,
        get32(sd, 12).unwrap_or(0) as usize,
        get32(sd, 16).unwrap_or(0) as usize,
    ];
    // owner, group: < offsetof(struct sid, sub_auth[255]) = 8 + 4 * 255
    for &len in &lens[..2] {
        if len >= 8 + 4 * 255 || offset + len > size {
            return false;
        }
        if len > 0 && !sid_valid_size(&sd[offset..offset + len], len) {
            return false;
        }
        offset += len;
    }
    for &len in &lens[2..] {
        if len >= MAX_ACL_LEN || offset + len > size {
            return false;
        }
        if len > 0 && !acl_is_valid(&sd[offset..offset + len]) {
            return false;
        }
        offset += len;
    }
    true
}

/// `token_access_check` for the cases the registry reaches (no privilege list returned).
/// Returns (status of the call, access status, granted access).
pub fn token_access_check(
    token: &Token,
    sd: &[u8],
    desired: u32,
    mapping: &GenericMap,
) -> (u32, u32, u32) {
    let mut current = 0u32;
    let mut denied = 0u32;
    let mut granted = 0u32;
    if desired & (GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL) != 0 {
        return (STATUS_GENERIC_NOT_MAPPED, 0, 0);
    }
    let Some(p) = Sd::parse(sd) else {
        return (STATUS_INVALID_SECURITY_DESCR, 0, 0);
    };
    let (Some(owner), Some(_)) = (p.owner, p.group) else {
        return (STATUS_INVALID_SECURITY_DESCR, 0, 0);
    };
    // 1: unprotected object
    let Some(dacl) = p.dacl.filter(|_| p.dacl_present()) else {
        let g = if desired & MAXIMUM_ALLOWED != 0 {
            mapping.all
        } else {
            desired
        };
        return (STATUS_SUCCESS, STATUS_SUCCESS, g);
    };
    // 2: system security
    if desired & ACCESS_SYSTEM_SECURITY != 0 {
        if token.has_privilege(SE_SECURITY_PRIVILEGE) {
            current |= ACCESS_SYSTEM_SECURITY;
            if desired == current {
                return (STATUS_SUCCESS, STATUS_SUCCESS, current);
            }
        } else {
            return (STATUS_SUCCESS, STATUS_PRIVILEGE_NOT_HELD, 0);
        }
    }
    // 3: owner
    if token.sid_present(owner, false) {
        current |= STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE;
        if desired == current {
            return (STATUS_SUCCESS, STATUS_SUCCESS, current);
        }
    }
    // 4: the DACL
    'aces: for (off, ty, fl, sz, mask) in aces(dacl) {
        let sid = &dacl[off + 8..off + sz];
        if fl & INHERIT_ONLY_ACE == 0 {
            match ty {
                ACCESS_DENIED_ACE_TYPE => {
                    if token.sid_present(sid, true) {
                        let a = map_access(mask, mapping);
                        if desired & MAXIMUM_ALLOWED != 0 {
                            denied |= a;
                        } else {
                            denied |= a & !current;
                            if desired & a != 0 {
                                break 'aces;
                            }
                        }
                    }
                }
                ACCESS_ALLOWED_ACE_TYPE if token.sid_present(sid, false) => {
                    let a = map_access(mask, mapping);
                    if desired & MAXIMUM_ALLOWED != 0 {
                        current |= a;
                    } else {
                        current |= a & !denied;
                    }
                }
                _ => {}
            }
        }
        // (Wine compares desired_access with *granted_access, which is still 0 here)
        if desired == granted {
            break;
        }
    }
    if desired & MAXIMUM_ALLOWED != 0 {
        granted = current & !denied;
    } else if current & desired == desired {
        granted = current & desired;
    } else {
        granted = 0;
    }
    let status = if granted != 0 {
        STATUS_SUCCESS
    } else {
        STATUS_ACCESS_DENIED
    };
    (STATUS_SUCCESS, status, granted)
}

fn acl_header(revision: u8, size: usize, count: usize) -> Vec<u8> {
    let mut v = vec![revision, 0];
    v.extend_from_slice(&(size as u16).to_le_bytes());
    v.extend_from_slice(&(count as u16).to_le_bytes());
    v.extend_from_slice(&[0, 0]);
    v
}

/// `extract_security_labels`.
pub fn extract_security_labels(sacl: &[u8]) -> Vec<u8> {
    let labels: Vec<(usize, usize)> = aces(sacl)
        .filter(|a| a.1 == SYSTEM_MANDATORY_LABEL_ACE_TYPE)
        .map(|a| (a.0, a.3))
        .collect();
    let size = 8 + labels.iter().map(|l| l.1).sum::<usize>();
    let mut v = acl_header(sacl[0], size, labels.len());
    for (o, s) in labels {
        v.extend_from_slice(&sacl[o..o + s]);
    }
    v
}

/// `replace_security_labels`; `Err(STATUS_INVALID_ACL)` when too big.
pub fn replace_security_labels(old: Option<&[u8]>, new: Option<&[u8]>) -> Result<Vec<u8>, u32> {
    let mut revision = ACL_REVISION;
    let mut parts: Vec<&[u8]> = Vec::new();
    if let Some(o) = old {
        revision = revision.max(o[0]);
        for a in aces(o).filter(|a| a.1 != SYSTEM_MANDATORY_LABEL_ACE_TYPE) {
            parts.push(&o[a.0..a.0 + a.3]);
        }
    }
    if let Some(n) = new {
        revision = revision.max(n[0]);
        for a in aces(n).filter(|a| a.1 == SYSTEM_MANDATORY_LABEL_ACE_TYPE) {
            parts.push(&n[a.0..a.0 + a.3]);
        }
    }
    let size = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    if size > MAX_ACL_LEN {
        return Err(STATUS_INVALID_ACL);
    }
    let mut v = acl_header(revision, size, parts.len());
    for p in parts {
        v.extend_from_slice(p);
    }
    Ok(v)
}

fn sd_build(control: u32, owner: &[u8], group: &[u8], sacl: &[u8], dacl: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(SD_HEADER + owner.len() + group.len() + sacl.len() + dacl.len());
    for x in [
        control,
        owner.len() as u32,
        group.len() as u32,
        sacl.len() as u32,
        dacl.len() as u32,
    ] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.extend_from_slice(owner);
    v.extend_from_slice(group);
    v.extend_from_slice(sacl);
    v.extend_from_slice(dacl);
    v
}

/// `set_sd_defaults_from_token`: the object's new descriptor from `sd` (validated), the
/// object's current one `old` and the process token's defaults. `Err(status)` on failure.
pub fn set_sd_defaults(
    old: Option<&[u8]>,
    sd: &[u8],
    set_info: u32,
    token: Option<&Token>,
) -> Result<Option<Vec<u8>>, u32> {
    if set_info == 0 {
        return Ok(None);
    }
    let new = Sd::parse(sd).ok_or(STATUS_INVALID_SECURITY_DESCR)?;
    let oldp = old.and_then(Sd::parse);
    let mut control = new.control & !SE_SELF_RELATIVE;

    let owner: &[u8] = if set_info & OWNER_SECURITY_INFORMATION != 0 && new.owner_len > 0 {
        new.owner.unwrap_or(&[])
    } else if let Some(o) = oldp.as_ref().and_then(|o| o.owner) {
        o
    } else if let Some(t) = token {
        &t.owner
    } else {
        &[]
    };
    let group: &[u8] = if set_info & GROUP_SECURITY_INFORMATION != 0 && new.group_len > 0 {
        new.group.unwrap_or(&[])
    } else if let Some(g) = oldp.as_ref().and_then(|o| o.group) {
        g
    } else if let Some(t) = token {
        &t.primary_group
    } else {
        &[]
    };

    let replaced;
    let sacl: &[u8] = if set_info & SACL_SECURITY_INFORMATION != 0 && new.sacl_present() {
        control |= SE_SACL_PRESENT;
        new.sacl.unwrap_or(&[])
    } else if set_info & LABEL_SECURITY_INFORMATION != 0 && new.sacl_present() {
        let old_sacl = oldp
            .as_ref()
            .filter(|o| o.control & SE_SACL_PRESENT != 0)
            .and_then(|o| o.sacl);
        replaced = replace_security_labels(old_sacl, new.sacl)?;
        control |= SE_SACL_PRESENT;
        &replaced
    } else {
        match oldp.as_ref() {
            Some(o) if o.sacl_present() => {
                control |= SE_SACL_PRESENT;
                o.sacl.unwrap_or(&[])
            }
            _ => &[],
        }
    };

    let dacl: &[u8] = if set_info & DACL_SECURITY_INFORMATION != 0 && new.dacl_present() {
        control |= SE_DACL_PRESENT;
        new.dacl.unwrap_or(&[])
    } else {
        match oldp.as_ref() {
            Some(o) if o.dacl_present() => {
                control |= SE_DACL_PRESENT;
                o.dacl.unwrap_or(&[])
            }
            _ => {
                if let Some(t) = token {
                    control |= SE_DACL_PRESENT;
                    t.default_dacl.as_deref().unwrap_or(&[])
                } else {
                    &[]
                }
            }
        }
    };
    Ok(Some(sd_build(control, owner, group, sacl, dacl)))
}

/// S-1-5-32-544 (Administrators), S-1-5-32-545 (Users).
pub fn builtin_sid(rid: u32) -> Vec<u8> {
    let mut v = vec![1u8, 2, 0, 0, 0, 0, 0, 5];
    v.extend_from_slice(&32u32.to_le_bytes());
    v.extend_from_slice(&rid.to_le_bytes());
    v
}

fn ace(sid: &[u8], ty: u8, flags: u8, mask: u32) -> Vec<u8> {
    let mut v = vec![ty, flags];
    v.extend_from_slice(&((8 + sid.len()) as u16).to_le_bytes());
    v.extend_from_slice(&mask.to_le_bytes());
    v.extend_from_slice(sid);
    v
}

/// `key_get_sd`'s default descriptor for a key without one (server/registry.c).
pub fn key_default_sd() -> Vec<u8> {
    let admins = builtin_sid(544);
    let users = builtin_sid(545);
    let a1 = ace(
        &users,
        ACCESS_ALLOWED_ACE_TYPE,
        INHERIT_ONLY_ACE | CONTAINER_INHERIT_ACE,
        GENERIC_READ,
    );
    let a2 = ace(
        &admins,
        ACCESS_ALLOWED_ACE_TYPE,
        0,
        0xf003f, /* KEY_ALL_ACCESS */
    );
    let mut dacl = acl_header(ACL_REVISION, 8 + a1.len() + a2.len(), 2);
    dacl.extend_from_slice(&a1);
    dacl.extend_from_slice(&a2);
    sd_build(SE_DACL_PRESENT, &admins, &admins, &[], &dacl)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_admin() -> Token {
        Token {
            user: vec![
                1, 5, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xe8, 3, 0, 0,
            ],
            owner: builtin_sid(544),
            primary_group: builtin_sid(545),
            default_dacl: None,
            groups: vec![(SE_GROUP_ENABLED, builtin_sid(544))],
            privs: vec![],
        }
    }

    #[test]
    fn default_sd_is_valid_and_grants_admins() {
        let sd = key_default_sd();
        assert!(sd_is_valid(&sd));
        let map = GenericMap {
            read: 0x20019,
            write: 0x20006,
            exec: 0x20039,
            all: 0xf003f,
        };
        let (st, ok, g) = token_access_check(&token_admin(), &sd, 0x1, &map);
        assert_eq!((st, ok, g), (0, 0, 1));
        let mut t = token_admin();
        t.groups.clear();
        let (_, ok, _) = token_access_check(&t, &sd, 0x1, &map);
        assert_eq!(ok, STATUS_ACCESS_DENIED);
        let (_, ok, g) = token_access_check(&token_admin(), &sd, MAXIMUM_ALLOWED, &map);
        assert_eq!((ok, g), (0, 0x1f003f)); // the owner adds STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE
    }

    #[test]
    fn defaults_fill_owner_group_dacl() {
        let mut sd = vec![0u8; SD_HEADER];
        sd[0] = SE_DACL_PRESENT as u8; // DACL present but empty (NULL DACL)
        let t = token_admin();
        let new = set_sd_defaults(None, &sd, 0xf, Some(&t)).unwrap().unwrap();
        let p = Sd::parse(&new).unwrap();
        assert_eq!(p.owner.unwrap(), &builtin_sid(544)[..]);
        assert_eq!(p.group.unwrap(), &builtin_sid(545)[..]);
        assert!(p.dacl_present() && p.dacl.is_none());
    }
}
