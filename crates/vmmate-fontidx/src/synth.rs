//! Synthetic fonts and an index reader for the tests (this crate's, the controller's and the
//! fake helper's); not used by the controller itself.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test tooling: builds and reads well-formed test data only"
)]

/// A `name` table (format 0) with records (platform, encoding, language, name id, string).
pub fn name_table(records: &[(u16, u16, u16, u16, &[u8])]) -> Vec<u8> {
    let mut t = Vec::new();
    let storage = 6 + 12 * records.len();
    t.extend_from_slice(&0u16.to_be_bytes());
    t.extend_from_slice(&(records.len() as u16).to_be_bytes());
    t.extend_from_slice(&(storage as u16).to_be_bytes());
    let mut strings = Vec::new();
    for (p, e, l, id, s) in records {
        for v in [*p, *e, *l, *id, s.len() as u16, strings.len() as u16] {
            t.extend_from_slice(&v.to_be_bytes());
        }
        strings.extend_from_slice(s);
    }
    t.extend_from_slice(&strings);
    t
}

fn utf16be(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// The tables of test FT-E1: `head` (54 bytes), `hhea` (36), `OS/2` (96, vendor `Test`), `name`
/// with (3,1,0x409) IDs 6, 1, 4 and (1,0,0) ID 2, and with `cff` a `CFF ` table.
pub fn ft_e1_tables(cff: bool) -> Vec<([u8; 4], Vec<u8>)> {
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&[0, 1, 0, 0]);
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&2048u16.to_be_bytes());
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&[0, 1, 0, 0]);
    hhea[4..6].copy_from_slice(&1900i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-500i16).to_be_bytes());
    let mut os2 = vec![0u8; 96];
    os2[0..2].copy_from_slice(&4u16.to_be_bytes());
    os2[4..6].copy_from_slice(&400u16.to_be_bytes());
    os2[58..62].copy_from_slice(b"Test");
    let name = name_table(&[
        (3, 1, 0x409, 6, &utf16be("Test-Regular")),
        (3, 1, 0x409, 1, &utf16be("Test")),
        (3, 1, 0x409, 4, &utf16be("Test Regular")),
        (1, 0, 0, 2, b"Regular"),
    ]);
    let mut t = vec![
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"OS/2", os2),
        (*b"name", name),
        (*b"cmap", vec![0, 0, 0, 0]),
    ];
    if cff {
        t.push((*b"CFF ", vec![1, 0, 4, 2, 0, 0, 0, 1, 2, 3]));
    }
    t
}

/// An sfnt whose table directory is at `base` in the file it will be part of (table offsets are
/// absolute): directory records in the order given, tables 4-byte aligned, each checksum the
/// tag's bytes read as a number.
pub fn sfnt_at(base: usize, version: [u8; 4], tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&version);
    let n = tables.len() as u16;
    for v in [n, 16, 0, 0] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    let mut at = base + 12 + 16 * tables.len();
    for (tag, b) in tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&u32::from_be_bytes(*tag).to_be_bytes());
        out.extend_from_slice(&(at as u32).to_be_bytes());
        out.extend_from_slice(&(b.len() as u32).to_be_bytes());
        at += b.len().next_multiple_of(4);
    }
    for (_, b) in tables {
        out.extend_from_slice(b);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// A one-face TrueType file.
pub fn sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    sfnt_at(0, [0, 1, 0, 0], tables)
}

/// A `ttcf` collection declaring `count` fonts whose offsets all point at one sfnt.
pub fn ttc_same(count: u32, tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let base = 12 + 4 * count as usize;
    let mut out = b"ttcf".to_vec();
    out.extend_from_slice(&[0, 1, 0, 0]);
    out.extend_from_slice(&count.to_be_bytes());
    for _ in 0..count {
        out.extend_from_slice(&(base as u32).to_be_bytes());
    }
    out.extend_from_slice(&sfnt_at(base, [0, 1, 0, 0], tables));
    out
}

/// One table of an sfnt blob, by tag.
pub fn table<'a>(sfnt: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    let n = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
    (0..n).find_map(|i| {
        let r = &sfnt[12 + 16 * i..28 + 16 * i];
        (&r[..4] == tag).then(|| {
            let off = u32::from_be_bytes(r[8..12].try_into().unwrap()) as usize;
            let len = u32::from_be_bytes(r[12..16].try_into().unwrap()) as usize;
            &sfnt[off..off + len]
        })
    })
}

/// The tags of an sfnt's directory, in order.
pub fn tags(sfnt: &[u8]) -> Vec<[u8; 4]> {
    let n = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
    (0..n)
        .map(|i| sfnt[12 + 16 * i..16 + 16 * i].try_into().unwrap())
        .collect()
}

fn le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// A face entry of an index read back: type, declared faces, metrics, payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadEntry {
    pub face_type: u32,
    pub declared: u32,
    pub metrics: Option<Vec<u8>>,
    pub payload: Vec<u8>,
}

/// A file record of an index or face cache read back: name, kind, entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRecord {
    pub name: Vec<u8>,
    pub kind: u32,
    pub entries: Vec<ReadEntry>,
}

/// An index read back (it must be valid): data directory, data records, host records.
pub fn read_index(b: &[u8]) -> (Vec<u8>, Vec<ReadRecord>, Vec<ReadRecord>) {
    assert!(crate::index::valid(b));
    let w = |i: usize| le(b, 8 + 4 * i) as usize;
    let path_off = w(2);
    let dir_end = b[path_off..].iter().position(|&x| x == 0).unwrap();
    let metrics_off = w(8);
    let recs = |mut at: usize, n: usize| {
        let mut out = Vec::new();
        for _ in 0..n {
            let len = le(b, at) as usize;
            let rec = &b[at..at + len];
            let nlen = le(rec, 12) as usize;
            let mut e = (16 + nlen + 1).next_multiple_of(4);
            let mut entries = Vec::new();
            for _ in 0..le(rec, 8) {
                let mi = le(rec, e + 12);
                let plen = le(rec, e + 16) as usize;
                entries.push(ReadEntry {
                    face_type: le(rec, e + 4),
                    declared: le(rec, e + 8),
                    metrics: (mi != u32::MAX).then(|| {
                        let o = metrics_off + 80 * mi as usize;
                        b[o..o + 80].to_vec()
                    }),
                    payload: rec[e + 20..e + 20 + plen].to_vec(),
                });
                e += le(rec, e) as usize;
            }
            out.push(ReadRecord {
                name: rec[16..16 + nlen].to_vec(),
                kind: le(rec, 4),
                entries,
            });
            at += len;
        }
        out
    };
    (
        b[path_off..path_off + dir_end].to_vec(),
        recs(w(4), w(3)),
        recs(w(6), w(5)),
    )
}

/// A face cache read back (it must be valid): per record the path, kind and blobs (as entries of
/// type 1 with their declared faces).
pub fn read_faces(b: &[u8]) -> Vec<ReadRecord> {
    assert!(crate::faces::valid(b));
    let mut at = 16;
    let mut out = Vec::new();
    for _ in 0..le(b, 12) {
        let len = le(b, at) as usize;
        let rec = &b[at..at + len];
        let plen = le(rec, 12) as usize;
        let mut f = (16 + plen + 1).next_multiple_of(4);
        let mut entries = Vec::new();
        for _ in 0..le(rec, 8) {
            let blen = le(rec, f) as usize;
            entries.push(ReadEntry {
                face_type: 1,
                declared: le(rec, f + 4),
                metrics: None,
                payload: rec[f + 8..f + 8 + blen].to_vec(),
            });
            f = (f + 8 + blen).next_multiple_of(4);
        }
        out.push(ReadRecord {
            name: rec[16..16 + plen].to_vec(),
            kind: le(rec, 4),
            entries,
        });
        at += len;
    }
    out
}

/// One face of a test response: type, declared faces, sfnt offset, metrics, payload.
pub type FaceSpec = (u32, u32, u32, Option<[u8; 80]>, Vec<u8>);

/// A helper response of protocol 1 (section 4): `None` is status 0; faces as (type, declared,
/// sfnt offset, metrics, payload).
pub fn response(faces: Option<&[FaceSpec]>) -> Vec<u8> {
    let mut out = b"MFM1".to_vec();
    let Some(faces) = faces else {
        out.extend_from_slice(&[0; 8]);
        return out;
    };
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(faces.len() as u32).to_le_bytes());
    for (t, d, o, m, p) in faces {
        let len = (104 + p.len()).next_multiple_of(4);
        for v in [len as u32, *t, *d, *o, u32::from(m.is_some())] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&m.unwrap_or([0; 80]));
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(p);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}
