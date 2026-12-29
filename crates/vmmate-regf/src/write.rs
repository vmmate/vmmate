// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-regf/LICENSE)
//! The regf writer: a [`Hive`] serialised fresh, in one pass, into compact 4 KB hive bins (a cell
//! never spans bins; a bin grows in 4 KB steps only for a cell bigger than 4 KB). The base block
//! follows the "Base block" section of Maxim Suhanov's regf specification
//! (<https://github.com/msuhanov/regf>), with the fields it lists for files saved offline.
//!
//! Version 1.3 writes lf leaves and plain data cells; 1.4+ writes big data (db) for values over
//! 16344 bytes; 1.5+ writes lh leaves.

use std::collections::HashMap;

use crate::err;
use crate::hive::{Hive, KeyId, ROOT};
use crate::regf::{
    self, BASE_BLOCK, BIG_DATA_SEGMENT, HBIN_ALIGN, HBIN_HEADER, LEAF_MAX, put_u16, put_u32,
    put_u64,
};

struct Out {
    data: Vec<u8>,
    bin_end: usize,
    cur: usize,
}

impl Out {
    fn alloc(&mut self, content: usize) -> Result<u32, u32> {
        let size = (4 + content + 7) & !7;
        if self.cur + size > self.bin_end {
            self.close_bin();
            let bin = (HBIN_HEADER + size).div_ceil(HBIN_ALIGN) * HBIN_ALIGN;
            let start = self.data.len();
            if start.checked_add(bin).is_none_or(|e| e > 0x7fff_f000) {
                return Err(err::NOT_ENOUGH_MEMORY); // past what a hive can address
            }
            // caller-sized (a value's data): never abort on OOM
            self.data
                .try_reserve(bin)
                .map_err(|_| err::NOT_ENOUGH_MEMORY)?;
            self.data.resize(start + bin, 0);
            self.data[start..start + 4].copy_from_slice(b"hbin");
            put_u32(&mut self.data, start + 4, start as u32);
            put_u32(&mut self.data, start + 8, bin as u32);
            self.cur = start + HBIN_HEADER;
            self.bin_end = start + bin;
        }
        let off = self.cur;
        put_u32(&mut self.data, off, (-(size as i64)) as u32);
        self.cur += size;
        Ok(off as u32)
    }

    fn close_bin(&mut self) {
        if self.cur < self.bin_end {
            let free = (self.bin_end - self.cur) as u32;
            put_u32(&mut self.data, self.cur, free);
        }
        self.cur = self.bin_end;
    }

    /// The content of the cell at `off` (after its size field).
    fn cell(&mut self, off: u32) -> &mut [u8] {
        let o = off as usize;
        let size = u32::from_le_bytes([
            self.data[o],
            self.data[o + 1],
            self.data[o + 2],
            self.data[o + 3],
        ]);
        let size = (size as i32).unsigned_abs() as usize;
        &mut self.data[o + 4..o + size]
    }

    fn put_blob(&mut self, bytes: &[u8]) -> Result<u32, u32> {
        let off = self.alloc(bytes.len())?;
        self.cell(off)[..bytes.len()].copy_from_slice(bytes);
        Ok(off)
    }
}

/// A count for a u16 field (ERROR_NOT_ENOUGH_MEMORY past it: more than the format addresses).
fn u16_of(n: usize) -> Result<u16, u32> {
    u16::try_from(n).map_err(|_| err::NOT_ENOUGH_MEMORY)
}

fn name_bytes(name: &[u16]) -> (Vec<u8>, bool) {
    if regf::compressible(name) {
        (name.iter().map(|&c| c as u8).collect(), true)
    } else {
        (name.iter().flat_map(|c| c.to_le_bytes()).collect(), false)
    }
}

fn data_cell(o: &mut Out, data: &[u8], minor: u32) -> Result<(u32, u32), u32> {
    let len = u32::try_from(data.len())
        .ok()
        .filter(|&l| l < 0x8000_0000)
        .ok_or(err::INVALID_PARAMETER)?;
    if len <= 4 {
        let mut inline = [0u8; 4];
        inline[..data.len()].copy_from_slice(data);
        return Ok((len | 0x8000_0000, u32::from_le_bytes(inline)));
    }
    if minor >= 4 && data.len() > BIG_DATA_SEGMENT {
        let segs: Vec<&[u8]> = data.chunks(BIG_DATA_SEGMENT).collect();
        let n = u16::try_from(segs.len()).map_err(|_| err::INVALID_PARAMETER)?;
        let mut offs = Vec::with_capacity(segs.len() * 4);
        for s in &segs {
            offs.extend_from_slice(&o.put_blob(s)?.to_le_bytes());
        }
        let list = o.put_blob(&offs)?;
        let db = o.alloc(8)?;
        let c = o.cell(db);
        c[..2].copy_from_slice(b"db");
        put_u16(c, 2, n);
        put_u32(c, 4, list);
        return Ok((len, db));
    }
    Ok((len, o.put_blob(data)?))
}

/// The subkey list of sorted children `(nk offset, name)`: one lf/lh leaf, or an ri of leaves.
fn subkey_list(o: &mut Out, kids: &[(u32, &[u16])], minor: u32) -> Result<u32, u32> {
    let sig: &[u8; 2] = if minor >= 5 { b"lh" } else { b"lf" };
    let leaf = |o: &mut Out, part: &[(u32, &[u16])]| -> Result<u32, u32> {
        let off = o.alloc(4 + 8 * part.len())?;
        let c = o.cell(off);
        c[..2].copy_from_slice(sig);
        put_u16(c, 2, u16_of(part.len())?);
        for (i, (nk, name)) in part.iter().enumerate() {
            put_u32(c, 4 + 8 * i, *nk);
            put_u32(
                c,
                8 + 8 * i,
                if minor >= 5 {
                    regf::lh_hash(name)
                } else {
                    regf::lf_hint(name)
                },
            );
        }
        Ok(off)
    };
    if kids.len() <= LEAF_MAX {
        return leaf(o, kids);
    }
    let mut leaves = Vec::new();
    for part in kids.chunks(LEAF_MAX) {
        leaves.push(leaf(o, part)?);
    }
    let count = u16_of(leaves.len())?; // more than 65535 leaves: past what a hive can address
    let ri = o.alloc(4 + 4 * leaves.len())?;
    let c = o.cell(ri);
    c[..2].copy_from_slice(b"ri");
    put_u16(c, 2, count);
    for (i, l) in leaves.iter().enumerate() {
        put_u32(c, 4 + 4 * i, *l);
    }
    Ok(ri)
}

/// The hive as a regf file of version 1.`minor` (3 to 6).
pub fn serialize(h: &Hive, minor: u32) -> Result<Vec<u8>, u32> {
    let mut o = Out {
        data: Vec::new(),
        bin_end: 0,
        cur: 0,
    };
    // phase A: every live key's nk cell, pre-order (the root first, at 0x20)
    let mut order: Vec<KeyId> = Vec::new();
    let mut nk_off: HashMap<KeyId, u32> = HashMap::new();
    let mut stack = vec![ROOT];
    while let Some(k) = stack.pop() {
        let key = h.key(k);
        let (nb, _) = name_bytes(&key.name);
        nk_off.insert(k, o.alloc(0x4c + nb.len())?);
        order.push(k);
        stack.extend(key.children.iter().rev());
    }
    // phase B: descriptors, classes, values, subkey lists; then the nk fields
    let mut sk_idx: HashMap<u32, usize> = HashMap::new(); // hive sd slot -> sk_order index
    let mut sk_order: Vec<(u32, u32)> = Vec::new(); // (sk offset, references)
    for &k in &order {
        let key = h.key(k);
        let sk = match sk_idx.get(&key.sd) {
            Some(&i) => {
                sk_order[i].1 += 1;
                sk_order[i].0
            }
            None => {
                let bytes = &h.sds[key.sd as usize].bytes;
                let s = o.alloc(0x14 + bytes.len())?;
                let c = o.cell(s);
                c[..2].copy_from_slice(b"sk");
                put_u32(c, 0x10, bytes.len() as u32);
                c[0x14..0x14 + bytes.len()].copy_from_slice(bytes);
                sk_idx.insert(key.sd, sk_order.len());
                sk_order.push((s, 1));
                s
            }
        };
        let class = match &key.class {
            Some(c) if !c.is_empty() => {
                let b: Vec<u8> = c.iter().flat_map(|u| u.to_le_bytes()).collect();
                Some((o.put_blob(&b)?, b.len()))
            }
            _ => None,
        };
        let mut vks = Vec::with_capacity(key.values.len());
        for v in &key.values {
            let (nb, comp) = name_bytes(&v.name);
            let (size, data_off) = data_cell(&mut o, &v.data, minor)?;
            let vk = o.alloc(0x14 + nb.len())?;
            let c = o.cell(vk);
            c[..2].copy_from_slice(b"vk");
            put_u16(c, 2, nb.len() as u16);
            put_u32(c, 4, size);
            put_u32(c, 8, data_off);
            put_u32(c, 0x0c, v.ty);
            put_u16(
                c,
                0x10,
                if comp && !nb.is_empty() {
                    regf::VALUE_COMP_NAME
                } else {
                    0
                },
            );
            c[0x14..0x14 + nb.len()].copy_from_slice(&nb);
            vks.extend_from_slice(&vk.to_le_bytes());
        }
        let val_list = if vks.is_empty() {
            u32::MAX
        } else {
            o.put_blob(&vks)?
        };
        let kids: Vec<(u32, &[u16])> = key
            .children
            .iter()
            .map(|&c| {
                (
                    nk_off.get(&c).copied().unwrap_or(u32::MAX),
                    h.key(c).name.as_slice(),
                )
            })
            .collect();
        let sub_list = if kids.is_empty() {
            u32::MAX
        } else {
            subkey_list(&mut o, &kids, minor)?
        };

        let info = h.info(k).unwrap_or_default();
        let (nb, comp) = name_bytes(&key.name);
        let nk = nk_off[&k];
        let parent = if k == ROOT {
            u32::MAX
        } else {
            nk_off.get(&key.parent).copied().unwrap_or(u32::MAX)
        };
        let c = o.cell(nk);
        c[..2].copy_from_slice(b"nk");
        put_u16(c, 2, key.flags | if comp { regf::KEY_COMP_NAME } else { 0 });
        put_u64(c, 4, key.last_write);
        put_u32(c, 0x10, parent);
        put_u32(c, 0x14, kids.len() as u32);
        put_u32(c, 0x1c, sub_list);
        put_u32(c, 0x20, u32::MAX);
        put_u32(c, 0x24, key.values.len() as u32);
        put_u32(c, 0x28, val_list);
        put_u32(c, 0x2c, sk);
        put_u32(c, 0x30, class.map_or(u32::MAX, |c| c.0));
        let max_name = (info.max_subkey_len * 2).min(0xffff)
            | u32::from(key.user_flags & 0xf) << 16
            | u32::from(key.virt_flags & 0xf) << 20
            | u32::from(key.debug) << 24;
        put_u32(c, 0x34, max_name);
        put_u32(c, 0x38, info.max_class_len * 2);
        put_u32(c, 0x3c, info.max_value_name_len * 2);
        put_u32(c, 0x40, info.max_value_len);
        put_u16(c, 0x48, nb.len() as u16);
        put_u16(c, 0x4a, class.map_or(0, |c| c.1) as u16);
        c[0x4c..0x4c + nb.len()].copy_from_slice(&nb);
    }
    // the sk cells form one circular list in allocation order
    let n = sk_order.len();
    for (i, &(s, refs)) in sk_order.iter().enumerate() {
        let next = sk_order[(i + 1) % n].0;
        let prev = sk_order[(i + n - 1) % n].0;
        let c = o.cell(s);
        put_u32(c, 4, next);
        put_u32(c, 8, prev);
        put_u32(c, 0x0c, refs);
    }
    o.close_bin();

    let mut file = vec![0u8; BASE_BLOCK];
    file[..4].copy_from_slice(b"regf");
    // equal sequence numbers: the last write completed
    put_u32(&mut file, 4, 1);
    put_u32(&mut file, 8, 1);
    // (12, last written: left 0, the save time goes to the serialization timestamp below)
    put_u32(&mut file, 20, 1); // major version
    put_u32(&mut file, 24, minor);
    put_u32(&mut file, 28, 0); // file type: a primary file
    put_u32(&mut file, 32, 1); // file format: direct memory load
    put_u32(&mut file, 36, nk_off[&ROOT]);
    put_u32(&mut file, 40, o.data.len() as u32);
    put_u32(&mut file, 44, 1); // clustering factor: 512-byte sectors
    // the offline library's fields in its current versions: signature, flags (1 is the only
    // value the specification knows) and, outside the checksum, the serialization timestamp
    file[176..180].copy_from_slice(b"OfRg");
    put_u32(&mut file, 180, 1);
    put_u64(&mut file, 512, regf::now_filetime());
    let sum = regf::base_checksum(&file);
    put_u32(&mut file, 508, sum);
    file.try_reserve_exact(o.data.len())
        .map_err(|_| err::NOT_ENOUGH_MEMORY)?;
    file.extend_from_slice(&o.data);
    Ok(file)
}
