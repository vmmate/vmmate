// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-regf/LICENSE)
//! The regf reader: a whole hive file parsed into a [`Hive`]. Hostile files are expected (an
//! app hands us any .dat): every offset is checked against the hive bin index, every cell is
//! taken at most once (no amplification through shared cells; only sk cells are shared, and
//! they are interned once), key nesting is bounded and a key reached twice is an error. Nothing
//! here can panic: indexing goes through `Le`/`get`, arithmetic is checked.

use std::collections::{HashMap, HashSet};

use crate::hive::{Hive, Key, KeyId, Value};
use crate::regf::{self, BASE_BLOCK, BIG_DATA_SEGMENT, HBIN_ALIGN, HBIN_HEADER, Le, MAX_DEPTH};
use crate::sd;

/// Why a file is not a hive we accept (OROpenHive reports ERROR_BADDB for all of them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bad {
    Header,
    Checksum,
    Version,
    Bins,
    Cell(u32),
    Key(u32),
    Value(u32),
    List(u32),
    Security(u32),
    Depth,
    Duplicate,
}

struct Bins<'a> {
    /// The hive bins data (offset 0 = the first hbin).
    data: &'a [u8],
    /// (start, end) of every hbin, sorted.
    bins: Vec<(usize, usize)>,
    /// Cells already taken (by offset).
    used: HashSet<u32>,
}

impl<'a> Bins<'a> {
    fn index(data: &'a [u8]) -> Result<Self, Bad> {
        let mut bins = Vec::new();
        let mut o = 0usize;
        while o < data.len() {
            if data.sub(o, 4) != Some(b"hbin") {
                return Err(Bad::Bins);
            }
            let off = data.u32_at(o + 4).ok_or(Bad::Bins)? as usize;
            let size = data.u32_at(o + 8).ok_or(Bad::Bins)? as usize;
            if off != o || size < HBIN_ALIGN || !size.is_multiple_of(HBIN_ALIGN) {
                return Err(Bad::Bins);
            }
            let end = o.checked_add(size).ok_or(Bad::Bins)?;
            if end > data.len() {
                return Err(Bad::Bins);
            }
            bins.push((o, end));
            o = end;
        }
        Ok(Self {
            data,
            bins,
            used: HashSet::new(),
        })
    }

    /// The content of the allocated cell at `off` (after its size field), unmarked.
    fn peek(&self, off: u32) -> Result<&'a [u8], Bad> {
        let o = off as usize;
        if off == u32::MAX || !o.is_multiple_of(8) {
            return Err(Bad::Cell(off));
        }
        let i = self.bins.partition_point(|&(s, _)| s <= o);
        let &(start, end) = i
            .checked_sub(1)
            .and_then(|i| self.bins.get(i))
            .ok_or(Bad::Cell(off))?;
        if o < start + HBIN_HEADER || o >= end {
            return Err(Bad::Cell(off));
        }
        let size = self.data.i32_at(o).ok_or(Bad::Cell(off))?;
        if size >= 0 {
            return Err(Bad::Cell(off)); // a free cell
        }
        let size = size.unsigned_abs() as usize;
        if size < 8 || o.checked_add(size).is_none_or(|e| e > end) {
            return Err(Bad::Cell(off));
        }
        self.data.sub(o + 4, size - 4).ok_or(Bad::Cell(off))
    }

    /// The content of the cell at `off`, which no other structure may have taken.
    fn take(&mut self, off: u32) -> Result<&'a [u8], Bad> {
        let c = self.peek(off)?;
        if !self.used.insert(off) {
            return Err(Bad::Cell(off));
        }
        Ok(c)
    }
}

fn name_from(raw: &[u8], compressed: bool) -> Vec<u16> {
    if compressed {
        raw.iter().map(|&b| u16::from(b)).collect()
    } else {
        raw.as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect()
    }
}

/// The subkey nk offsets of a list cell (lf/lh/li, or an ri of those).
fn subkey_offsets(b: &mut Bins<'_>, off: u32, out: &mut Vec<u32>, nested: bool) -> Result<(), Bad> {
    let c = b.take(off)?;
    let sig = c.sub(0, 2).ok_or(Bad::List(off))?;
    let n = usize::from(c.u16_at(2).ok_or(Bad::List(off))?);
    let stride = match sig {
        b"lf" | b"lh" => 8,
        b"li" | b"ri" => 4,
        _ => return Err(Bad::List(off)),
    };
    if 4 + n * stride > c.len() {
        return Err(Bad::List(off));
    }
    for i in 0..n {
        let e = c.u32_at(4 + i * stride).ok_or(Bad::List(off))?;
        if sig == b"ri" {
            if nested {
                return Err(Bad::List(off)); // an ri under an ri
            }
            subkey_offsets(b, e, out, true)?;
        } else {
            out.push(e);
        }
    }
    Ok(())
}

fn value_data(b: &mut Bins<'_>, vk: &[u8], minor: u32, at: u32) -> Result<Vec<u8>, Bad> {
    let raw_size = vk.u32_at(4).ok_or(Bad::Value(at))?;
    let off = vk.u32_at(8).ok_or(Bad::Value(at))?;
    if raw_size & 0x8000_0000 != 0 {
        let len = (raw_size & 0x7fff_ffff) as usize;
        if len > 4 {
            return Err(Bad::Value(at));
        }
        return Ok(off.to_le_bytes()[..len].to_vec());
    }
    let len = raw_size as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    let c = b.take(off)?;
    if minor >= 4 && len > BIG_DATA_SEGMENT && c.sub(0, 2) == Some(b"db") {
        let n = usize::from(c.u16_at(2).ok_or(Bad::Value(at))?);
        let list_off = c.u32_at(4).ok_or(Bad::Value(at))?;
        let list = b.take(list_off)?;
        if n == 0 || n * 4 > list.len() {
            return Err(Bad::Value(at));
        }
        // never reserve more than the file holds (a hostile size field)
        let mut data = Vec::with_capacity(len.min(b.data.len()));
        for i in 0..n {
            let seg = list.u32_at(i * 4).ok_or(Bad::Value(at))?;
            let s = b.take(seg)?;
            let want = (len - data.len()).min(BIG_DATA_SEGMENT).min(s.len());
            data.extend_from_slice(s.get(..want).ok_or(Bad::Value(at))?);
            if data.len() == len {
                break;
            }
        }
        if data.len() != len {
            return Err(Bad::Value(at));
        }
        return Ok(data);
    }
    Ok(c.get(..len).ok_or(Bad::Value(at))?.to_vec())
}

fn parse_value(b: &mut Bins<'_>, off: u32, minor: u32) -> Result<Value, Bad> {
    let vk = b.take(off)?;
    if vk.sub(0, 2) != Some(b"vk") || vk.len() < 0x14 {
        return Err(Bad::Value(off));
    }
    let name_len = usize::from(vk.u16_at(2).ok_or(Bad::Value(off))?);
    let ty = vk.u32_at(0x0c).ok_or(Bad::Value(off))?;
    let flags = vk.u16_at(0x10).ok_or(Bad::Value(off))?;
    let raw = vk.sub(0x14, name_len).ok_or(Bad::Value(off))?;
    let name = name_from(raw, flags & regf::VALUE_COMP_NAME != 0);
    let data = value_data(b, vk, minor, off)?;
    Ok(Value {
        uname: regf::upcase_name(&name),
        name,
        ty,
        data,
    })
}

/// Parses a whole hive file.
pub fn parse(file: &[u8]) -> Result<Hive, Bad> {
    let head = file.get(..BASE_BLOCK).ok_or(Bad::Header)?;
    if head.sub(0, 4) != Some(b"regf") {
        return Err(Bad::Header);
    }
    if head.u32_at(508) != Some(regf::base_checksum(head)) {
        return Err(Bad::Checksum);
    }
    let major = head.u32_at(20).ok_or(Bad::Header)?;
    let minor = head.u32_at(24).ok_or(Bad::Header)?;
    if major != 1 || !(2..=6).contains(&minor) {
        return Err(Bad::Version);
    }
    // file type 0 = primary file; format 1 = direct memory load
    if head.u32_at(28) != Some(0) || head.u32_at(32) != Some(1) {
        return Err(Bad::Header);
    }
    let root_off = head.u32_at(36).ok_or(Bad::Header)?;
    let size = head.u32_at(40).ok_or(Bad::Header)? as usize;
    if size == 0 || !size.is_multiple_of(HBIN_ALIGN) {
        return Err(Bad::Bins);
    }
    let data = file.sub(BASE_BLOCK, size).ok_or(Bad::Bins)?;
    let mut b = Bins::index(data)?;

    let mut hive = Hive::empty();
    let mut sds: HashMap<u32, u32> = HashMap::new(); // sk offset -> hive sd slot
    let mut seen_keys: HashSet<u32> = HashSet::new();
    // (nk offset, parent id, depth)
    let mut stack: Vec<(u32, KeyId, usize)> = vec![(root_off, u32::MAX, 0)];
    while let Some((off, parent, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(Bad::Depth);
        }
        if !seen_keys.insert(off) {
            return Err(Bad::Key(off));
        }
        let nk = b.take(off)?;
        if nk.sub(0, 2) != Some(b"nk") || nk.len() < 0x4c {
            return Err(Bad::Key(off));
        }
        let bad = Bad::Key(off);
        let flags = nk.u16_at(2).ok_or(bad)?;
        if flags & regf::KEY_PREDEF_HANDLE != 0 {
            return Err(bad); // its value-count field is a handle: not a key we can model
        }
        let last_write = nk.u64_at(4).ok_or(bad)?;
        let n_sub = nk.u32_at(0x14).ok_or(bad)? as usize;
        let sub_list = nk.u32_at(0x1c).ok_or(bad)?;
        let n_val = nk.u32_at(0x24).ok_or(bad)? as usize;
        let val_list = nk.u32_at(0x28).ok_or(bad)?;
        let sk_off = nk.u32_at(0x2c).ok_or(bad)?;
        let class_off = nk.u32_at(0x30).ok_or(bad)?;
        let max_name = nk.u32_at(0x34).ok_or(bad)?;
        let name_len = usize::from(nk.u16_at(0x48).ok_or(bad)?);
        let class_len = usize::from(nk.u16_at(0x4a).ok_or(bad)?);
        let raw_name = nk.sub(0x4c, name_len).ok_or(bad)?;
        let name = name_from(raw_name, flags & regf::KEY_COMP_NAME != 0);
        // a '\\' in a name would make the key unreachable by path (and ambiguous)
        if name.is_empty() && parent != u32::MAX
            || name.len() > regf::MAX_KEY_NAME
            || name.contains(&u16::from(b'\\'))
        {
            return Err(bad);
        }

        // the descriptor (shared between keys: interned once per sk cell)
        let sdi = match sds.get(&sk_off) {
            Some(&i) => {
                hive.sds[i as usize].refs += 1;
                i
            }
            None => {
                let sk = b.take(sk_off)?;
                if sk.sub(0, 2) != Some(b"sk") {
                    return Err(Bad::Security(sk_off));
                }
                let len = sk.u32_at(0x10).ok_or(Bad::Security(sk_off))? as usize;
                let raw = sk.sub(0x14, len).ok_or(Bad::Security(sk_off))?;
                let canon = sd::canonical(raw).ok_or(Bad::Security(sk_off))?;
                let i = hive.intern_sd(canon);
                sds.insert(sk_off, i);
                i
            }
        };

        let mut key = Key::new(&name, parent, sdi);
        key.last_write = last_write;
        key.flags = flags & !regf::KEY_FLAGS_COMPUTED;
        key.user_flags = ((max_name >> 16) & 0xf) as u8;
        key.virt_flags = ((max_name >> 20) & 0xf) as u8;
        key.debug = (max_name >> 24) as u8;
        if class_len > 0 && class_off != u32::MAX {
            let c = b.take(class_off)?;
            let raw = c.sub(0, class_len & !1).ok_or(bad)?;
            key.class = Some(name_from(raw, false));
        }
        if n_val > 0 {
            let list = b.take(val_list)?;
            if n_val.checked_mul(4).is_none_or(|l| l > list.len()) {
                return Err(bad);
            }
            let mut seen = HashSet::new();
            for i in 0..n_val {
                let vo = list.u32_at(i * 4).ok_or(bad)?;
                let v = parse_value(&mut b, vo, minor)?;
                if !seen.insert(v.uname.clone()) {
                    return Err(Bad::Duplicate);
                }
                key.values.push(v);
            }
        }
        let id = hive.push_key(key);
        if parent != u32::MAX {
            hive.keys[parent as usize].children.push(id);
        }
        if n_sub > 0 {
            let mut subs = Vec::new();
            subkey_offsets(&mut b, sub_list, &mut subs, false)?;
            if subs.len() != n_sub {
                return Err(Bad::List(sub_list));
            }
            for s in subs.into_iter().rev() {
                stack.push((s, id, depth + 1));
            }
        }
    }
    for k in 0..hive.keys.len() {
        hive.sort_children(k as KeyId)
            .map_err(|()| Bad::Duplicate)?;
    }
    Ok(hive)
}
