//! The 32-bit version block (VS_VERSIONINFO and its String/StringFileInfo/Var children):
//! each node is `wLength, wValueLength, wType, szKey[]`, its value at the next 4-byte boundary
//! after the key's NUL, its children at the next 4-byte boundary after the value (wValueLength
//! bytes, or characters when wType is 1), its sibling `wLength` rounded up to 4 further on.
//! Every read is bounded by the root's wLength; anything outside it or odd is a decline (None).

/// A found value: byte offset from the block's start and the length VerQueryValueW reports
/// (the node's wValueLength).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Value {
    pub offset: usize,
    pub len: u16,
}

/// The block at `p` as a slice of its root's wLength bytes; None for a 16-bit block (its key
/// starts where a 32-bit block's wType is) or a length too small for a header.
///
/// # Safety
/// `p` points to a version block whose first `wLength` bytes are readable.
pub unsafe fn block<'a>(p: *const u8) -> Option<&'a [u8]> {
    // SAFETY: the first 6 bytes of a version block (header) are readable by contract.
    let (len, ty0) = unsafe { (u16::from_le_bytes([*p, *p.add(1)]), *p.add(4)) };
    if ty0 >= b' ' || len < 6 {
        return None;
    }
    // SAFETY: wLength bytes are readable by contract.
    Some(unsafe { core::slice::from_raw_parts(p, usize::from(len)) })
}

/// A NUL-terminated wide string (without the NUL); empty for null.
///
/// # Safety
/// `p` is null or NUL-terminated.
pub unsafe fn wstr<'a>(p: *const u16) -> &'a [u16] {
    if p.is_null() {
        return &[];
    }
    let mut n = 0;
    // SAFETY: reading up to the terminator.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: n readable characters.
    unsafe { core::slice::from_raw_parts(p, n) }
}

fn word(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

const fn align4(v: usize) -> usize {
    (v + 3) & !3
}

/// One node: `(start, wLength, wValueLength, wType, key start, key chars, value start)`.
struct Node {
    start: usize,
    len: usize,
    value_len: u16,
    ty: u16,
    key: usize,
    key_chars: usize,
    value: usize,
}

fn node(b: &[u8], start: usize) -> Option<Node> {
    let len = usize::from(word(b, start)?);
    let value_len = word(b, start + 2)?;
    let ty = word(b, start + 4)?;
    let key = start + 6;
    let mut k = 0;
    while word(b, key + 2 * k)? != 0 {
        k += 1;
    }
    let value = start + align4(key + 2 * (k + 1) - start);
    Some(Node {
        start,
        len,
        value_len,
        ty,
        key,
        key_chars: k,
        value,
    })
}

/// The children's start: the value's size (characters for text) rounded up to 4.
fn children(n: &Node) -> usize {
    let bytes = usize::from(n.value_len) * if n.ty != 0 { 2 } else { 1 };
    n.value + align4(bytes)
}

/// ASCII case-insensitive equality of a node key and a path component; None when a non-ASCII
/// character would need Unicode case folding (decline).
fn key_eq(b: &[u8], n: &Node, comp: &[u16]) -> Option<bool> {
    if n.key_chars != comp.len() {
        return Some(false);
    }
    for (i, &c) in comp.iter().enumerate() {
        let k = word(b, n.key + 2 * i)?;
        if k == c {
            continue;
        }
        if k >= 0x80 || c >= 0x80 {
            return None;
        }
        if !(k as u8).eq_ignore_ascii_case(&(c as u8)) {
            return Some(false);
        }
    }
    Some(true)
}

/// VerQueryValueW on a 32-bit block: the path's components (backslash-separated, empty ones
/// skipped; an empty path is the root) matched case-insensitively against child keys. None:
/// not found (Wine's answer then sets the error) or a block this code does not trust.
pub fn query(b: &[u8], path: &[u16]) -> Option<Value> {
    let mut n = node(b, 0)?;
    for comp in path
        .split(|&c| c == u16::from(b'\\'))
        .filter(|c| !c.is_empty())
    {
        let end = n.start + n.len;
        let mut c = children(&n);
        let mut found = None;
        while c < end {
            let child = node(b, c)?;
            if key_eq(b, &child, comp)? {
                found = Some(child);
                break;
            }
            if child.len == 0 {
                return None;
            }
            c += align4(child.len);
        }
        n = found?;
    }
    // an empty value: the key's terminating NUL, as Windows answers
    let offset = if n.value >= n.start + n.len {
        n.key + 2 * n.key_chars
    } else {
        n.value
    };
    if offset > b.len() {
        return None;
    }
    Some(Value {
        offset,
        len: n.value_len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node: header, key, padding, value bytes, padding, children; wLength fixed up.
    fn mk(key: &str, ty: u16, value: &[u8], value_len: u16, kids: &[Vec<u8>]) -> Vec<u8> {
        let mut v = vec![0u8; 6];
        v[2..4].copy_from_slice(&value_len.to_le_bytes());
        v[4..6].copy_from_slice(&ty.to_le_bytes());
        for c in key.encode_utf16().chain([0]) {
            v.extend(c.to_le_bytes());
        }
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
        v.extend(value);
        let len_no_kids = v.len();
        for k in kids {
            while !v.len().is_multiple_of(4) {
                v.push(0);
            }
            v.extend(k);
        }
        let l = if kids.is_empty() {
            len_no_kids
        } else {
            v.len()
        } as u16;
        v[0..2].copy_from_slice(&l.to_le_bytes());
        v
    }

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn sample() -> Vec<u8> {
        let fixed: Vec<u8> = (0..52).map(|i| i as u8).collect();
        let s = |k: &str, val: &str| {
            let mut b: Vec<u8> = val
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            let n = (b.len() / 2) as u16;
            while !b.len().is_multiple_of(4) {
                b.push(0);
            }
            mk(k, 1, &b, n, &[])
        };
        let table = mk(
            "040904b0",
            1,
            &[],
            0,
            &[
                s("FileVersion", "1.2.3.4"),
                s("ProductName", "Demo"),
                s("Empty", ""),
            ],
        );
        let sfi = mk("StringFileInfo", 1, &[], 0, &[table]);
        let var = mk("Translation", 0, &[0x09, 0x04, 0xb0, 0x04], 4, &[]);
        let vfi = mk("VarFileInfo", 1, &[], 0, &[var]);
        mk("VS_VERSION_INFO", 0, &fixed, 52, &[sfi, vfi])
    }

    fn get(b: &[u8], v: Value) -> &[u8] {
        &b[v.offset..]
    }

    #[test]
    fn root_and_children() {
        let b = sample();
        let r = query(&b, &w("\\")).unwrap();
        assert_eq!(r.len, 52);
        assert_eq!(&get(&b, r)[..4], &[0, 1, 2, 3]);
        assert_eq!(query(&b, &[]), Some(r));
        let t = query(&b, &w("\\VarFileInfo\\Translation")).unwrap();
        assert_eq!(
            (t.len, &get(&b, t)[..4]),
            (4, &[0x09, 0x04, 0xb0, 0x04][..])
        );
        let f = query(&b, &w("\\StringFileInfo\\040904B0\\fileversion")).unwrap();
        assert_eq!(f.len, 8);
        let got: Vec<u16> = get(&b, f)
            .chunks(2)
            .take(7)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&got).unwrap(), "1.2.3.4");
        // doubled and trailing separators are skipped
        assert_eq!(
            query(&b, &w("\\\\StringFileInfo\\\\040904b0\\FileVersion\\")),
            Some(f)
        );
    }

    #[test]
    fn misses_and_declines() {
        let b = sample();
        assert_eq!(query(&b, &w("\\StringFileInfo\\040904b0\\Nope")), None);
        assert_eq!(query(&b, &w("\\StringFileInfo\\0409")), None);
        // non-ASCII comparison declines
        assert_eq!(query(&b, &w("\\StringFil\u{e9}Info")), None);
        // truncated block: no panic, decline
        for cut in 0..b.len() {
            let _ = query(&b[..cut], &w("\\StringFileInfo\\040904b0\\ProductName"));
        }
    }

    #[test]
    fn empty_value_points_at_the_key_end() {
        let b = sample();
        let e = query(&b, &w("\\StringFileInfo\\040904b0\\Empty")).unwrap();
        assert_eq!(e.len, 1);
        let p = query(&b, &w("\\StringFileInfo\\040904b0\\ProductName")).unwrap();
        assert_eq!(p.len, 5);
    }

    #[test]
    fn sixteen_bit_blocks_decline() {
        let mut b = sample();
        // SAFETY: a full block.
        assert!(unsafe { block(b.as_ptr()) }.is_some());
        b[4] = b'V'; // a 16-bit block's key starts at offset 4
        // SAFETY: as above.
        assert!(unsafe { block(b.as_ptr()) }.is_none());
    }
}
