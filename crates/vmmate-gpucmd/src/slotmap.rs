//! The register-to-slot map a Direct3D 12 pipeline attaches to its shaders' bytecode.
//!
//! The D3D12 front end replays on the D3D11 executor's slot model (docs/designs/d3d12.md 12.3).
//! A root signature whose registers do not fit the slots as they are (registers past a class's
//! slot limit, or register spaces other than 0, as Godot's NIR-to-DXIL shaders use) gets
//! compact slots per stage, and the shader created for that pipeline carries the map after its
//! DXBC container: the container (as long as its header says), then `n` entries of five
//! little-endian u32 (class, space, first register, count, first slot), then `n`, then
//! `MAGIC`. The executor translates the container with the map. Both sides use this module.
//!
//! Classes: 0 SRV, 1 UAV, 2 CBV, 3 sampler (D3D12_DESCRIPTOR_RANGE_TYPE).

use alloc::vec::Vec;

pub const MAGIC: &[u8; 4] = b"MVSM";
/// An entry whose `slot` has this bit set is a *heap range* (protocol 1.19, d3d12.md 12.19):
/// its registers are read from descriptor heap records starting at heap table
/// `slot & !HEAP_TABLE` (< `cmd::limits::HEAP_TABLES` = 64, the `Ext::HeapTables` base the stage
/// set), not from slots; `count` may be `u32::MAX` (unbounded).
pub const HEAP_TABLE: u32 = 0x8000_0000;
/// Entries one map holds at most (a root signature has at most 64 parameters of 64 DWORDs; its
/// tables can hold many ranges, but no stage binds more than 128 + 14 + 16 + 8 slots).
pub const MAX_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub class: u32,
    pub space: u32,
    pub lower: u32,
    pub count: u32,
    pub slot: u32,
}

/// The DXBC container's own length (its header's total size), if `code` starts with one.
fn container_len(code: &[u8]) -> Option<usize> {
    if code.get(..4)? != b"DXBC" {
        return None;
    }
    let total = u32::from_le_bytes(code.get(24..28)?.try_into().ok()?) as usize;
    (total >= 32 && total <= code.len()).then_some(total)
}

/// `code`'s container without anything after it.
pub fn strip(code: &[u8]) -> &[u8] {
    container_len(code).map_or(code, |n| &code[..n])
}

/// The container with `map` attached (an empty map attaches nothing). Anything after the
/// container in `code` (an app's own trailer) is dropped. None: not a container, or too many
/// entries.
pub fn attach(code: &[u8], map: &[Entry]) -> Option<Vec<u8>> {
    let n = container_len(code)?;
    if map.len() > MAX_ENTRIES {
        return None;
    }
    let mut out = Vec::with_capacity(n + map.len() * 20 + 8);
    out.extend_from_slice(&code[..n]);
    if map.is_empty() {
        return Some(out);
    }
    for e in map {
        for v in [e.class, e.space, e.lower, e.count, e.slot] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out.extend_from_slice(&(map.len() as u32).to_le_bytes());
    out.extend_from_slice(MAGIC);
    Some(out)
}

/// The container and its attached map. Without a map (no `MAGIC` at the end) the bytes come
/// back unchanged: D3D11 apps may pass a bytecode length past their container. Err: a map
/// that is not well formed.
pub fn split(code: &[u8]) -> Result<(&[u8], Option<Vec<Entry>>), &'static str> {
    let Some(n) = container_len(code) else {
        return Ok((code, None));
    };
    let (container, rest) = code.split_at(n);
    if rest.len() < 8 || &rest[rest.len() - 4..] != MAGIC {
        return Ok((code, None));
    }
    let tail = rest.len() - 8;
    let count = u32::from_le_bytes(rest[tail..tail + 4].try_into().map_err(|_| "slot map")?);
    let count = count as usize;
    if count == 0 || count > MAX_ENTRIES || count.checked_mul(20) != Some(tail) {
        return Err("slot map size");
    }
    let word = |i: usize| u32::from_le_bytes(rest[i * 4..i * 4 + 4].try_into().unwrap_or([0; 4]));
    let map = (0..count)
        .map(|k| {
            let b = k * 5;
            Entry {
                class: word(b),
                space: word(b + 1),
                lower: word(b + 2),
                count: word(b + 3),
                slot: word(b + 4),
            }
        })
        .collect::<Vec<_>>();
    if map.iter().any(|e| e.class > 3) {
        return Err("slot map class");
    }
    if map.iter().any(|e| {
        e.slot & HEAP_TABLE != 0 && e.slot & !HEAP_TABLE >= crate::cmd::limits::HEAP_TABLES
    }) {
        return Err("slot map heap table");
    }
    Ok((container, Some(map)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn container(len: usize) -> Vec<u8> {
        let mut c = vec![0u8; len];
        c[..4].copy_from_slice(b"DXBC");
        c[24..28].copy_from_slice(&(len as u32).to_le_bytes());
        c
    }

    #[test]
    fn round_trip() {
        let c = container(40);
        let map = [
            Entry {
                class: 2,
                space: 0,
                lower: 1_700_000_000,
                count: 1,
                slot: 0,
            },
            Entry {
                class: 0,
                space: 3,
                lower: 100_000,
                count: 12,
                slot: 4,
            },
        ];
        let a = attach(&c, &map).unwrap();
        assert_eq!(a.len(), 40 + 40 + 8);
        let (body, m) = split(&a).unwrap();
        assert_eq!(body, &c[..]);
        assert_eq!(m.unwrap(), map);
        assert_eq!(strip(&a), &c[..]);
        // an empty map attaches nothing, and an app's trailing bytes are dropped
        let mut app = c.clone();
        app.extend_from_slice(b"junkMVSM");
        assert_eq!(attach(&app, &[]).unwrap(), c);
        assert_eq!(split(&c).unwrap(), (&c[..], None));
    }

    /// Heap-range entries (protocol 1.19): the table index must be below the 16 tables.
    #[test]
    fn heap_table_entries() {
        let c = container(40);
        let e = |slot| Entry {
            class: 0,
            space: 21,
            lower: 0,
            count: u32::MAX,
            slot,
        };
        let a = attach(&c, &[e(HEAP_TABLE | 63)]).unwrap();
        assert_eq!(split(&a).unwrap().1.unwrap(), [e(HEAP_TABLE | 63)]);
        let a = attach(&c, &[e(HEAP_TABLE | 64)]).unwrap();
        assert!(split(&a).is_err());
    }

    #[test]
    fn hostile_trailers() {
        let c = container(40);
        let mut a = attach(
            &c,
            &[Entry {
                class: 1,
                space: 0,
                lower: 0,
                count: 1,
                slot: 0,
            }],
        )
        .unwrap();
        // count larger than the bytes present
        let n = a.len();
        a[n - 8..n - 4].copy_from_slice(&2u32.to_le_bytes());
        assert!(split(&a).is_err());
        a[n - 8..n - 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(split(&a).is_err());
        a[n - 8..n - 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(split(&a).is_err());
        // bad class
        let mut b = attach(
            &c,
            &[Entry {
                class: 9,
                space: 0,
                lower: 0,
                count: 1,
                slot: 0,
            }],
        )
        .unwrap();
        assert!(split(&b).is_err());
        // bytes past the container without the magic come back whole (D3D11 apps' lengths)
        b.truncate(c.len() + 3);
        assert_eq!(split(&b).unwrap(), (&b[..], None));
        let mut j = c.clone();
        j.extend_from_slice(&[0; 12]);
        assert_eq!(split(&j).unwrap(), (&j[..], None));
        // the magic with too few bytes for its count
        let mut k = c.clone();
        k.extend_from_slice(b"\x01\0\0\0MVSM");
        assert!(split(&k).is_err());
        // a header claiming more than the bytes: not a container, passed through
        let mut h = container(40);
        h[24..28].copy_from_slice(&400u32.to_le_bytes());
        assert_eq!(split(&h).unwrap().1, None);
        assert!(attach(&h, &[]).is_none());
    }
}
