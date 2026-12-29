// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-regf/LICENSE)
//! Self-relative security descriptors: validation, canonical form, the parts selected by a
//! SECURITY_INFORMATION mask, and inheritance from a parent key (offline: no token, so the owner
//! and group come from the creator's descriptor or the parent).
//!
//! The canonical form (what the hive stores and what deduplicates sk cells) is a self-relative
//! descriptor with its parts in the order owner, group, SACL, DACL and no slack.

use crate::regf::Le;

pub const SE_DACL_PRESENT: u16 = 0x0004;
pub const SE_SACL_PRESENT: u16 = 0x0010;
pub const SE_DACL_AUTO_INHERITED: u16 = 0x0400;
pub const SE_SACL_AUTO_INHERITED: u16 = 0x0800;
pub const SE_DACL_PROTECTED: u16 = 0x1000;
pub const SE_SACL_PROTECTED: u16 = 0x2000;
pub const SE_SELF_RELATIVE: u16 = 0x8000;
/// Control bits kept in the canonical form (the rest are recomputed or meaningless offline).
const CONTROL_KEPT: u16 = 0x0001 // SE_OWNER_DEFAULTED
    | 0x0002 // SE_GROUP_DEFAULTED
    | SE_DACL_PRESENT
    | 0x0008 // SE_DACL_DEFAULTED
    | SE_SACL_PRESENT
    | 0x0020 // SE_SACL_DEFAULTED
    | 0x0100 // SE_DACL_AUTO_INHERIT_REQ
    | 0x0200 // SE_SACL_AUTO_INHERIT_REQ
    | SE_DACL_AUTO_INHERITED
    | SE_SACL_AUTO_INHERITED
    | SE_DACL_PROTECTED
    | SE_SACL_PROTECTED
    | 0x4000; // SE_RM_CONTROL_VALID

pub const OWNER_SECURITY_INFORMATION: u32 = 0x1;
pub const GROUP_SECURITY_INFORMATION: u32 = 0x2;
pub const DACL_SECURITY_INFORMATION: u32 = 0x4;
pub const SACL_SECURITY_INFORMATION: u32 = 0x8;
pub const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
pub const PROTECTED_SACL_SECURITY_INFORMATION: u32 = 0x4000_0000;
pub const UNPROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x2000_0000;
pub const UNPROTECTED_SACL_SECURITY_INFORMATION: u32 = 0x1000_0000;

const OBJECT_INHERIT_ACE: u8 = 0x01;
pub(crate) const CONTAINER_INHERIT_ACE: u8 = 0x02;
const NO_PROPAGATE_INHERIT_ACE: u8 = 0x04;
pub(crate) const INHERIT_ONLY_ACE: u8 = 0x08;
pub(crate) const INHERITED_ACE: u8 = 0x10;

/// One descriptor taken apart (borrowed parts, each already validated).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parts {
    pub control: u16,
    pub owner: Option<Vec<u8>>,
    pub group: Option<Vec<u8>>,
    /// Some only with SE_SACL_PRESENT; an empty Vec is a NULL SACL.
    pub sacl: Option<Vec<u8>>,
    /// Some only with SE_DACL_PRESENT; an empty Vec is a NULL DACL.
    pub dacl: Option<Vec<u8>>,
}

/// Length of a valid SID at the start of `b`.
#[must_use]
pub fn sid_len(b: &[u8]) -> Option<usize> {
    let rev = *b.first()?;
    let n = usize::from(*b.get(1)?);
    if rev != 1 || n > 15 {
        return None;
    }
    let len = 8 + 4 * n;
    (b.len() >= len).then_some(len)
}

/// Length of a valid ACL at the start of `b` (its size field, every ACE checked).
#[must_use]
pub fn acl_len(b: &[u8]) -> Option<usize> {
    let rev = *b.first()?;
    if !(2..=4).contains(&rev) {
        return None;
    }
    let size = usize::from(b.u16_at(2)?);
    let count = usize::from(b.u16_at(4)?);
    if size < 8 || size > b.len() || !size.is_multiple_of(4) {
        return None;
    }
    let mut o = 8;
    for _ in 0..count {
        let ace_size = usize::from(b.u16_at(o + 2)?);
        if ace_size < 8 || !ace_size.is_multiple_of(4) || o + ace_size > size {
            return None;
        }
        o += ace_size;
    }
    Some(size)
}

/// The parts of a self-relative descriptor (`b` may be longer than it).
#[must_use]
pub fn parse(b: &[u8]) -> Option<Parts> {
    if *b.first()? != 1 {
        return None;
    }
    let control = b.u16_at(2)?;
    if control & SE_SELF_RELATIVE == 0 {
        return None;
    }
    let part = |field: usize, f: fn(&[u8]) -> Option<usize>| -> Option<Option<Vec<u8>>> {
        let off = usize::try_from(b.u32_at(field)?).ok()?;
        if off == 0 {
            return Some(None);
        }
        if off < 20 {
            return None;
        }
        let rest = b.get(off..)?;
        let len = f(rest)?;
        Some(Some(rest.get(..len)?.to_vec()))
    };
    let owner = part(4, sid_len)?;
    let group = part(8, sid_len)?;
    let sacl = if control & SE_SACL_PRESENT != 0 {
        Some(part(12, acl_len)?.unwrap_or_default())
    } else {
        None
    };
    let dacl = if control & SE_DACL_PRESENT != 0 {
        Some(part(16, acl_len)?.unwrap_or_default())
    } else {
        None
    };
    Some(Parts {
        control: control & CONTROL_KEPT,
        owner,
        group,
        sacl,
        dacl,
    })
}

/// The canonical self-relative descriptor of `p`.
#[must_use]
pub fn build(p: &Parts) -> Vec<u8> {
    let mut control =
        (p.control & CONTROL_KEPT & !(SE_DACL_PRESENT | SE_SACL_PRESENT)) | SE_SELF_RELATIVE;
    if p.sacl.is_some() {
        control |= SE_SACL_PRESENT;
    }
    if p.dacl.is_some() {
        control |= SE_DACL_PRESENT;
    }
    let mut out = vec![0u8; 20];
    out[0] = 1;
    out[2..4].copy_from_slice(&control.to_le_bytes());
    let add = |field: usize, part: Option<&Vec<u8>>, out: &mut Vec<u8>| {
        if let Some(v) = part.filter(|v| !v.is_empty()) {
            let off = out.len() as u32;
            out[field..field + 4].copy_from_slice(&off.to_le_bytes());
            out.extend_from_slice(v);
        }
    };
    add(4, p.owner.as_ref(), &mut out);
    add(8, p.group.as_ref(), &mut out);
    add(12, p.sacl.as_ref(), &mut out);
    add(16, p.dacl.as_ref(), &mut out);
    out
}

/// `b` validated and in canonical form.
#[must_use]
pub fn canonical(b: &[u8]) -> Option<Vec<u8>> {
    parse(b).map(|p| build(&p))
}

/// The parts of `sd` that `info` selects, as a canonical descriptor (ORGetKeySecurity).
#[must_use]
pub fn select(sd: &[u8], info: u32) -> Vec<u8> {
    let p = parse(sd).unwrap_or_default();
    let mut q = Parts {
        control: 0,
        ..Parts::default()
    };
    if info & OWNER_SECURITY_INFORMATION != 0 {
        q.owner = p.owner;
        q.control |= p.control & 0x0001;
    }
    if info & GROUP_SECURITY_INFORMATION != 0 {
        q.group = p.group;
        q.control |= p.control & 0x0002;
    }
    if info & DACL_SECURITY_INFORMATION != 0 {
        q.dacl = p.dacl;
        q.control |= p.control & (0x0008 | 0x0100 | SE_DACL_AUTO_INHERITED | SE_DACL_PROTECTED);
    }
    if info & SACL_SECURITY_INFORMATION != 0 {
        q.sacl = p.sacl;
        q.control |= p.control & (0x0020 | 0x0200 | SE_SACL_AUTO_INHERITED | SE_SACL_PROTECTED);
    }
    build(&q)
}

/// `old` with the parts `info` selects taken from `new` (ORSetKeySecurity). None when `info`
/// sets the owner or group and `new` has none.
#[must_use]
pub fn merge(old: &[u8], info: u32, new: &Parts) -> Option<Vec<u8>> {
    let mut p = parse(old).unwrap_or_default();
    if info & OWNER_SECURITY_INFORMATION != 0 {
        p.owner = Some(new.owner.clone()?);
    }
    if info & GROUP_SECURITY_INFORMATION != 0 {
        p.group = Some(new.group.clone()?);
    }
    if info & DACL_SECURITY_INFORMATION != 0 {
        p.dacl.clone_from(&new.dacl);
        p.control = (p.control & !(SE_DACL_AUTO_INHERITED | SE_DACL_PROTECTED))
            | (new.control & (SE_DACL_AUTO_INHERITED | SE_DACL_PROTECTED));
    }
    if info & SACL_SECURITY_INFORMATION != 0 {
        p.sacl.clone_from(&new.sacl);
        p.control = (p.control & !(SE_SACL_AUTO_INHERITED | SE_SACL_PROTECTED))
            | (new.control & (SE_SACL_AUTO_INHERITED | SE_SACL_PROTECTED));
    }
    if info & PROTECTED_DACL_SECURITY_INFORMATION != 0 {
        p.control |= SE_DACL_PROTECTED;
    } else if info & UNPROTECTED_DACL_SECURITY_INFORMATION != 0 {
        p.control &= !SE_DACL_PROTECTED;
    }
    if info & PROTECTED_SACL_SECURITY_INFORMATION != 0 {
        p.control |= SE_SACL_PROTECTED;
    } else if info & UNPROTECTED_SACL_SECURITY_INFORMATION != 0 {
        p.control &= !SE_SACL_PROTECTED;
    }
    Some(build(&p))
}

/// The key generic mapping (GENERIC_READ/WRITE/EXECUTE/ALL -> KEY_READ/KEY_WRITE/KEY_EXECUTE/
/// KEY_ALL_ACCESS).
fn map_generic(mask: u32) -> u32 {
    let mut m = mask & 0x0fff_ffff;
    if mask & 0x8000_0000 != 0 {
        m |= 0x0002_0019;
    }
    if mask & 0x4000_0000 != 0 {
        m |= 0x0002_0006;
    }
    if mask & 0x2000_0000 != 0 {
        m |= 0x0002_0019;
    }
    if mask & 0x1000_0000 != 0 {
        m |= 0x000f_003f;
    }
    m
}

const CREATOR_OWNER: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0];
const CREATOR_GROUP: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 3, 1, 0, 0, 0];

/// The ACEs a child container inherits from a parent ACL (a Windows-style subset: CI ACEs become
/// effective and stay inheritable, OI-only ones inherit-only; generic rights and CREATOR
/// OWNER/GROUP are resolved in the effective copy, the original kept for grandchildren).
fn inherited_aces(parent_acl: &[u8], owner: Option<&[u8]>, group: Option<&[u8]>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let count = usize::from(parent_acl.u16_at(4).unwrap_or(0));
    let mut o = 8;
    for _ in 0..count {
        let Some(size) = parent_acl.u16_at(o + 2).map(usize::from) else {
            break;
        };
        let Some(ace) = parent_acl.sub(o, size) else {
            break;
        };
        o += size;
        let flags = ace[1];
        let ty = ace[0];
        let ci = flags & CONTAINER_INHERIT_ACE != 0;
        let oi = flags & OBJECT_INHERIT_ACE != 0;
        let np = flags & NO_PROPAGATE_INHERIT_ACE != 0;
        if !ci && !(oi && !np) {
            continue;
        }
        if !ci {
            // object-inherit only: passes through a container as inherit-only
            let mut a = ace.to_vec();
            a[1] = flags | INHERIT_ONLY_ACE | INHERITED_ACE;
            out.push(a);
            continue;
        }
        // the effective copy: generic rights mapped, CREATOR OWNER/GROUP resolved, no inherit
        // flags; when the ACE also keeps propagating and changed, the original goes on as
        // inherit-only for grandchildren
        let basic = ty <= 3; // ACCESS_ALLOWED/DENIED, SYSTEM_AUDIT/ALARM: SID at 8
        let mask = ace.u32_at(4).unwrap_or(0);
        let sid = ace.get(8..).unwrap_or_default();
        let creator = basic && (sid.starts_with(&CREATOR_OWNER) || sid.starts_with(&CREATOR_GROUP));
        let changes = map_generic(mask) != mask || creator;
        if np || changes {
            let mut eff = ace.to_vec();
            eff[1] = INHERITED_ACE;
            eff[4..8].copy_from_slice(&map_generic(mask).to_le_bytes());
            if creator {
                let who = if sid.starts_with(&CREATOR_OWNER) {
                    owner
                } else {
                    group
                };
                if let Some(who) = who {
                    let mut a = eff[..8].to_vec();
                    a.extend_from_slice(who);
                    let len = a.len() as u16;
                    a[2..4].copy_from_slice(&len.to_le_bytes());
                    eff = a;
                }
            }
            out.push(eff);
            if !np {
                let mut orig = ace.to_vec();
                orig[1] = flags | INHERIT_ONLY_ACE | INHERITED_ACE;
                out.push(orig);
            }
        } else {
            let mut eff = ace.to_vec();
            eff[1] = (flags & !INHERIT_ONLY_ACE) | INHERITED_ACE;
            out.push(eff);
        }
    }
    out
}

pub(crate) fn acl_from(rev: u8, aces: &[Vec<u8>]) -> Option<Vec<u8>> {
    let size = 8 + aces.iter().map(Vec::len).sum::<usize>();
    let size16 = u16::try_from(size).ok()?;
    let count = u16::try_from(aces.len()).ok()?;
    let mut acl = vec![rev, 0, 0, 0, 0, 0, 0, 0];
    acl[2..4].copy_from_slice(&size16.to_le_bytes());
    acl[4..6].copy_from_slice(&count.to_le_bytes());
    for a in aces {
        acl.extend_from_slice(a);
    }
    Some(acl)
}

fn explicit_aces(acl: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let count = usize::from(acl.u16_at(4).unwrap_or(0));
    let mut o = 8;
    for _ in 0..count {
        let Some(size) = acl.u16_at(o + 2).map(usize::from) else {
            break;
        };
        let Some(ace) = acl.sub(o, size) else { break };
        o += size;
        if ace[1] & INHERITED_ACE == 0 {
            out.push(ace.to_vec());
        }
    }
    out
}

/// The descriptor of a new child key: the creator's parts where given, the parent's owner and
/// group otherwise, the creator's explicit ACEs followed by the ACEs inherited from the parent
/// (unless the creator's ACL is protected).
#[must_use]
/// None when the resulting ACL would not fit (over 64 KB): the create fails rather than
/// dropping the DACL, which would grant everyone access.
pub fn inherit(parent: &[u8], creator: Option<&Parts>) -> Option<Vec<u8>> {
    let p = parse(parent).unwrap_or_default();
    let c = creator.cloned().unwrap_or_default();
    let owner = c.owner.clone().or_else(|| p.owner.clone());
    let group = c.group.clone().or_else(|| p.group.clone());
    let mut control = c.control & !(SE_DACL_PRESENT | SE_SACL_PRESENT);
    let mut one = |own: Option<&Vec<u8>>, par: Option<&Vec<u8>>, protected: u16, auto: u16| {
        // the higher revision of the two (an inherited object ACE needs revision 4)
        let rev = own
            .and_then(|a| a.first().copied())
            .max(par.and_then(|a| a.first().copied()))
            .unwrap_or(2);
        let inh = if c.control & protected != 0 {
            Vec::new()
        } else {
            par.filter(|a| !a.is_empty())
                .map(|a| inherited_aces(a, owner.as_deref(), group.as_deref()))
                .unwrap_or_default()
        };
        Ok::<_, ()>(match own {
            Some(a) if a.is_empty() => Some(Vec::new()), // creator's NULL ACL
            Some(a) => {
                let mut aces = explicit_aces(a);
                if !inh.is_empty() {
                    control |= auto;
                }
                aces.extend(inh);
                Some(acl_from(rev, &aces).ok_or(())?)
            }
            // nothing inherited: the parent's state carries over (absent, NULL, or an empty ACL
            // where it had ACEs that do not inherit; offline there is no token default DACL)
            None if inh.is_empty() => match par {
                None => None,
                Some(a) if a.is_empty() => Some(Vec::new()),
                Some(_) => Some(acl_from(rev, &[]).ok_or(())?),
            },
            None => {
                control |= p.control & auto;
                Some(acl_from(rev, &inh).ok_or(())?)
            }
        })
    };
    let dacl = one(
        c.dacl.as_ref(),
        p.dacl.as_ref(),
        SE_DACL_PROTECTED,
        SE_DACL_AUTO_INHERITED,
    )
    .ok()?;
    let sacl = one(
        c.sacl.as_ref(),
        p.sacl.as_ref(),
        SE_SACL_PROTECTED,
        SE_SACL_AUTO_INHERITED,
    )
    .ok()?;
    Some(build(&Parts {
        control,
        owner,
        group,
        sacl,
        dacl,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sd::default_root_sd;

    #[test]
    fn generic_ace_splits() {
        // DACL: one ACE allowed, CI, GENERIC_ALL, Everyone
        let ace = [
            0u8,
            CONTAINER_INHERIT_ACE,
            20,
            0,
            0,
            0,
            0,
            0x10,
            1,
            1,
            0,
            0,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            0,
        ];
        let acl = acl_from(2, &[ace.to_vec()]).expect("acl");
        let parent = build(&Parts {
            dacl: Some(acl),
            ..Parts::default()
        });
        let child = parse(&inherit(&parent, None).expect("fits")).expect("valid");
        let dacl = child.dacl.expect("dacl");
        assert_eq!(dacl.u16_at(4), Some(2));
        assert_eq!(dacl.u32_at(12), Some(0x000f_003f));
        assert_eq!(dacl[8 + 1], INHERITED_ACE);
        assert_eq!(
            dacl[28 + 1],
            CONTAINER_INHERIT_ACE | INHERIT_ONLY_ACE | INHERITED_ACE
        );
    }

    #[test]
    fn select_and_merge() {
        let dacl_only = select(&default_root_sd(), DACL_SECURITY_INFORMATION);
        let p = parse(&dacl_only).expect("valid");
        assert!(p.owner.is_none() && p.dacl.is_some());
        let none = Parts {
            control: 0,
            dacl: Some(Vec::new()),
            ..Parts::default()
        };
        let m = merge(&default_root_sd(), DACL_SECURITY_INFORMATION, &none).expect("merged");
        let q = parse(&m).expect("valid");
        assert_eq!(q.dacl, Some(Vec::new()));
        assert!(q.owner.is_some());
        assert!(merge(&default_root_sd(), OWNER_SECURITY_INFORMATION, &none).is_none());
    }

    #[test]
    fn rejects_bad() {
        assert!(parse(&[]).is_none());
        assert!(parse(&[1, 0, 0, 0]).is_none());
        let mut b = default_root_sd();
        let dacl = b.u32_at(16).expect("offset") as usize;
        b[dacl + 2] = 0xff; // ACL size past the end
        assert!(parse(&b).is_none());
        let mut b = default_root_sd();
        b[4] = 0x10; // owner inside the header
        assert!(parse(&b).is_none());
        assert!(sid_len(&[1, 16, 0, 0, 0, 0, 0, 5]).is_none());
    }
}
