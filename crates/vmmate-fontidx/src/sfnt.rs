//! The face rules of docs/specs/controller-font-index.md section 5: which font files are read
//! here (FONT-3, FONT-4), which faces are accepted (FONT-5, FONT-6), and the one-face sfnt blob
//! a face gets (FONT-8 to FONT-11a). Sources: the OpenType specification ("Font file", "Font
//! collections", "Table directory", `head`, `hhea`, `OS/2`, `name`), Apple's TrueType Reference
//! Manual (bitmap tables), Adobe Technical Note #5176 (the CFF header).
//!
//! Everything read from a font is bounds-checked before use, with 64-bit offsets.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::source::Source;

/// Faces a file may have (FONT-4; the formats' limit too).
pub const MAX_FACES: u32 = 256;
/// The largest table copied into a blob: a face with a larger `head`, `hhea`, `OS/2` or `name`
/// stays in-process (FONT-INV-2: always correct, only slower).
pub const MAX_TABLE: u64 = 8 << 20;
/// Blob bytes one file may give at most: tables may overlap and a collection's faces may share
/// one directory, so a small file could otherwise ask for gigabytes of copies (FONT-INV-3). A
/// file over it stays in-process (FONT-INV-2). It equals the face cache's cap, which no file
/// over it could fit anyway.
pub const MAX_FILE_BLOBS: u64 = 32 << 20;

/// `ttcf`: a collection.
const TTCF: [u8; 4] = *b"ttcf";
/// TrueType outlines.
const TRUE_V1: [u8; 4] = [0, 1, 0, 0];
/// CFF outlines.
const OTTO: [u8; 4] = *b"OTTO";

/// Tables a blob holds as complete copies (FONT-8), with their least sizes (FONT-6 item 3).
const KEPT: [([u8; 4], u64); 4] = [
    (*b"head", 54),
    (*b"hhea", 36),
    (*b"OS/2", 86),
    (*b"name", 6),
];
/// The CFF table: only its 4-byte header goes into the blob (FONT-9).
const CFF: [u8; 4] = *b"CFF ";
/// Tables that leave a face to win32u (FONT-6 item 5): embedded and colour bitmaps, Apple's
/// bitmap tables, variable fonts.
const REFUSED: [[u8; 4]; 11] = [
    *b"EBLC", *b"EBDT", *b"EBSC", *b"CBLC", *b"CBDT", *b"sbix", *b"bloc", *b"bdat", *b"bhed",
    *b"CFF2", *b"fvar",
];

pub(crate) fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    let s = b.get(o..o.checked_add(2)?)?;
    Some(u16::from_be_bytes(s.try_into().ok()?))
}

pub(crate) fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    let s = b.get(o..o.checked_add(4)?)?;
    Some(u32::from_be_bytes(s.try_into().ok()?))
}

/// One table record of a face's table directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Table {
    pub tag: [u8; 4],
    pub checksum: u32,
    pub offset: u64,
    pub length: u64,
}

/// A face FONT-6 and FONT-11 accept: its table records and the blob's reduced `name` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Face {
    pub tables: Vec<Table>,
    pub name: Vec<u8>,
}

/// The table directory offsets of a file's faces (FONT-3, FONT-4); `None`: the file stays
/// in-process at this level (not an sfnt or a collection of 1 to 256 faces).
pub fn face_offsets(src: &dyn Source) -> Option<Vec<u64>> {
    let head = src.read(0, 12.min(src.size()))?;
    let tag: [u8; 4] = head.get(..4)?.try_into().ok()?;
    if tag == TRUE_V1 || tag == OTTO {
        return Some(vec![0]);
    }
    if tag != TTCF {
        return None;
    }
    let count = u32_at(&head, 8)?;
    if count == 0 || count > MAX_FACES {
        return None;
    }
    let dir = src.read(12, u64::from(count) * 4)?;
    (0..count as usize)
        .map(|i| u32_at(&dir, i * 4).map(u64::from))
        .collect()
}

/// The face whose directory is at `offset` when FONT-6 and FONT-11 accept it.
pub fn accept(src: &dyn Source, offset: u64) -> Option<Face> {
    check(src, offset).ok()
}

/// Why a face is not accepted: the first rule of FONT-3, FONT-6, FONT-11 or [`MAX_TABLE`] it
/// fails, in the order [`check`] applies them (diagnostics; [`accept`] is its `ok()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// FONT-6 item 1: the table directory does not lie inside the file.
    Directory,
    /// FONT-3: the member's version is neither 0x00010000 nor `OTTO`.
    Version([u8; 4]),
    /// FONT-6 item 2: this table's offset plus length is outside the file, or its length is 0.
    TableBounds([u8; 4]),
    /// FONT-6 item 5: this table is present.
    Refused([u8; 4]),
    /// FONT-6 item 2: a tag occurs twice.
    DuplicateTag,
    /// FONT-6 item 3: this table is missing.
    Missing([u8; 4]),
    /// FONT-6 item 3: this table is shorter than its least size (its length).
    Short([u8; 4], u64),
    /// [`MAX_TABLE`] (FONT-INV-2): this table is larger (its length).
    Large([u8; 4], u64),
    /// FONT-6 item 4: the `name` table's format, record array or strings.
    Name,
    /// FONT-11: a kept `name` record (ID 1, 2 or 4) has a language ID of 0x8000 or above.
    LanguageTag,
    /// FONT-11: the reduced `name` table does not fit its 16-bit counts and offsets.
    NameSize,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tag = |t: &[u8; 4]| String::from_utf8_lossy(t).escape_debug().to_string();
        match self {
            Refusal::Directory => {
                write!(f, "FONT-6 item 1: the table directory is outside the file")
            }
            Refusal::Version(v) => write!(f, "FONT-3: member version {v:02x?} is not an sfnt"),
            Refusal::TableBounds(t) => write!(
                f,
                "FONT-6 item 2: table '{}' is outside the file or empty",
                tag(t)
            ),
            Refusal::Refused(t) => write!(f, "FONT-6 item 5: table '{}' is present", tag(t)),
            Refusal::DuplicateTag => write!(f, "FONT-6 item 2: a tag occurs twice"),
            Refusal::Missing(t) => write!(f, "FONT-6 item 3: no '{}' table", tag(t)),
            Refusal::Short(t, n) => {
                write!(
                    f,
                    "FONT-6 item 3: table '{}' has {n} bytes, too few",
                    tag(t)
                )
            }
            Refusal::Large(t, n) => write!(
                f,
                "MAX_TABLE (FONT-INV-2): table '{}' has {n} bytes, over {MAX_TABLE}",
                tag(t)
            ),
            Refusal::Name => write!(f, "FONT-6 item 4: the 'name' table's records or strings"),
            Refusal::LanguageTag => write!(
                f,
                "FONT-11: a name ID 1, 2 or 4 record refers to a language tag (0x8000 or above)"
            ),
            Refusal::NameSize => write!(f, "FONT-11: the reduced 'name' exceeds 16-bit offsets"),
        }
    }
}

/// The face whose directory is at `offset`, or the first rule that refuses it.
pub fn check(src: &dyn Source, offset: u64) -> Result<Face, Refusal> {
    examine(src, offset, false, true)
        .map_err(|r| r.into_iter().next().unwrap_or(Refusal::Directory))
}

/// Every rule that refuses the face at `offset` (empty: accepted), in [`check`]'s order. Rules that
/// need what an earlier refusal makes unreadable are not looked at: a directory that cannot be read
/// or a member that is not an sfnt gives that one refusal, and a table outside the file is not read.
pub fn refusals(src: &dyn Source, offset: u64) -> Vec<Refusal> {
    examine(src, offset, true, true).err().unwrap_or_default()
}

/// The face rules: `all` goes on after a refusal to collect the others; `item5` applies FONT-6
/// item 5 (off only for [`why`]'s blob bound, which asks what the file would give without it).
fn examine(src: &dyn Source, offset: u64, all: bool, item5: bool) -> Result<Face, Vec<Refusal>> {
    let size = src.size();
    let head = src.read(offset, 12).ok_or(vec![Refusal::Directory])?;
    let version: [u8; 4] = head
        .get(..4)
        .and_then(|v| v.try_into().ok())
        .ok_or(vec![Refusal::Directory])?;
    // a collection's member is an sfnt too; another version is left to win32u
    if version != TRUE_V1 && version != OTTO {
        return Err(vec![Refusal::Version(version)]);
    }
    let n = u64::from(u16_at(&head, 4).ok_or(vec![Refusal::Directory])?);
    let recs = offset
        .checked_add(12)
        .and_then(|at| src.read(at, n * 16))
        .ok_or(vec![Refusal::Directory])?;
    let mut out: Vec<Refusal> = Vec::new();
    let mut tables: Vec<Table> = Vec::with_capacity(n as usize);
    let mut tags: Vec<[u8; 4]> = Vec::with_capacity(n as usize);
    let mut outside: Vec<[u8; 4]> = Vec::new();
    for i in 0..n as usize {
        let Some(t) = recs.get(i * 16..i * 16 + 16).and_then(|r| {
            Some(Table {
                tag: r.get(..4)?.try_into().ok()?,
                checksum: u32_at(r, 4)?,
                offset: u64::from(u32_at(r, 8)?),
                length: u64::from(u32_at(r, 12)?),
            })
        }) else {
            out.push(Refusal::Directory);
            return Err(out);
        };
        tags.push(t.tag);
        if t.length == 0 || t.offset.checked_add(t.length).is_none_or(|end| end > size) {
            out.push(Refusal::TableBounds(t.tag));
            if !all {
                return Err(out);
            }
            outside.push(t.tag);
            continue;
        }
        if item5 && REFUSED.contains(&t.tag) {
            out.push(Refusal::Refused(t.tag));
            if !all {
                return Err(out);
            }
        }
        tables.push(t);
    }
    tags.sort_unstable();
    let n_tags = tags.len();
    tags.dedup();
    if tags.len() != n_tags {
        out.push(Refusal::DuplicateTag);
        if !all {
            return Err(out);
        }
    }
    let mut name_fits = false;
    for (tag, least) in KEPT {
        if outside.contains(&tag) {
            continue;
        }
        let refusal = match tables.iter().find(|t| t.tag == tag) {
            None => Some(Refusal::Missing(tag)),
            Some(t) if t.length < least => Some(Refusal::Short(tag, t.length)),
            Some(t) if t.length > MAX_TABLE => Some(Refusal::Large(tag, t.length)),
            Some(_) => {
                name_fits |= &tag == b"name";
                None
            }
        };
        if let Some(r) = refusal {
            out.push(r);
            if !all {
                return Err(out);
            }
        }
    }
    let mut name = Vec::new();
    if let Some(t) = tables
        .iter()
        .find(|t| &t.tag == b"name")
        .filter(|_| name_fits)
    {
        match src.read(t.offset, t.length) {
            None => out.push(Refusal::TableBounds(*b"name")),
            Some(raw) if !name_ok(&raw) => out.push(Refusal::Name),
            Some(raw) => match reduce_name(&raw) {
                Ok(reduced) => name = reduced,
                Err(r) => out.push(r),
            },
        }
    }
    if out.is_empty() {
        Ok(Face { tables, name })
    } else {
        Err(out)
    }
}

/// FONT-11: the blob's `name` table. Format 0 with only the records of name IDs 1, 2 and 4, all of
/// them, in their original order with platform, encoding, language and name ID unchanged; the
/// storage holds exactly their strings, unchanged, and records that share one string in the
/// original share one copy. Refused (the face is not accepted) when a kept record refers to a
/// language tag (language ID 0x8000 or above), or the strings do not fit 16-bit offsets. `t` has
/// passed [`name_ok`].
fn reduce_name(t: &[u8]) -> Result<Vec<u8>, Refusal> {
    let count = usize::from(u16_at(t, 2).ok_or(Refusal::Name)?);
    let mut kept: Vec<[u16; 6]> = Vec::new();
    for i in 0..count {
        let at = 6 + 12 * i;
        let mut r = [0u16; 6];
        for (k, v) in r.iter_mut().enumerate() {
            *v = u16_at(t, at + 2 * k).ok_or(Refusal::Name)?;
        }
        let [_, _, language, id, _, _] = r;
        if !matches!(id, 1 | 2 | 4) {
            continue;
        }
        if language >= 0x8000 {
            return Err(Refusal::LanguageTag);
        }
        kept.push(r);
    }
    reduced(t, &kept).ok_or(Refusal::NameSize)
}

/// The reduced table of [`reduce_name`] for its kept records.
fn reduced(t: &[u8], kept: &[[u16; 6]]) -> Option<Vec<u8>> {
    let storage = usize::from(u16_at(t, 4)?);
    let n = u16::try_from(kept.len()).ok()?;
    let mut out = Vec::with_capacity(6 + 12 * kept.len());
    for v in [0, n, 12u16.checked_mul(n)?.checked_add(6)?] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    let mut strings: Vec<u8> = Vec::new();
    let mut placed: std::collections::HashMap<(u16, u16), u16> = std::collections::HashMap::new();
    for &[platform, encoding, language, id, len, off] in kept {
        let at = match placed.get(&(off, len)) {
            Some(&at) => at,
            None => {
                let at = u16::try_from(strings.len()).ok()?;
                let s = storage.checked_add(usize::from(off))?;
                strings.extend_from_slice(t.get(s..s.checked_add(usize::from(len))?)?);
                placed.insert((off, len), at);
                at
            }
        };
        for v in [platform, encoding, language, id, len, at] {
            out.extend_from_slice(&v.to_be_bytes());
        }
    }
    out.extend_from_slice(&strings);
    Some(out)
}

/// FONT-6 item 4: format 0 or 1, the record array inside the table, every string inside it (and
/// for format 1 the language-tag records and their strings too).
fn name_ok(t: &[u8]) -> bool {
    let check = || -> Option<bool> {
        let format = u16_at(t, 0)?;
        if format > 1 {
            return Some(false);
        }
        let count = usize::from(u16_at(t, 2)?);
        let storage = usize::from(u16_at(t, 4)?);
        let inside = |off: usize, len: usize| {
            storage
                .checked_add(off)
                .and_then(|s| s.checked_add(len))
                .is_some_and(|end| end <= t.len())
        };
        let mut at = 6usize;
        for _ in 0..count {
            let len = usize::from(u16_at(t, at + 8)?);
            let off = usize::from(u16_at(t, at + 10)?);
            if !inside(off, len) {
                return Some(false);
            }
            at += 12;
        }
        if at > t.len() {
            return Some(false);
        }
        if format == 1 {
            let tags = usize::from(u16_at(t, at)?);
            at += 2;
            for _ in 0..tags {
                let len = usize::from(u16_at(t, at)?);
                let off = usize::from(u16_at(t, at + 2)?);
                if !inside(off, len) {
                    return Some(false);
                }
                at += 4;
            }
            if at > t.len() {
                return Some(false);
            }
        }
        Some(true)
    };
    check().unwrap_or(false)
}

/// Tables a blob copies whole (FONT-8); its `name` is FONT-11's.
const WHOLE: [[u8; 4]; 3] = [*b"head", *b"hhea", *b"OS/2"];

/// The one-face sfnt of FONT-8 to FONT-11a for an accepted face: complete copies of `head`,
/// `hhea` and `OS/2`, the reduced `name`, and the first four bytes of `CFF ` when the face has
/// one, and nothing else; records sorted by tag, tables 4-byte aligned with zero padding,
/// checksums as in the original (FONT-10).
pub fn blob(src: &dyn Source, face: &Face) -> Option<Vec<u8>> {
    let tables = &face.tables;
    let mut parts: Vec<(Table, Vec<u8>)> = Vec::with_capacity(5);
    for tag in WHOLE {
        let t = *tables.iter().find(|t| t.tag == tag)?;
        parts.push((t, src.read(t.offset, t.length)?));
    }
    let name = *tables.iter().find(|t| &t.tag == b"name")?;
    parts.push((
        Table {
            length: face.name.len() as u64,
            ..name
        },
        face.name.clone(),
    ));
    if let Some(t) = tables.iter().find(|t| t.tag == CFF) {
        let keep = t.length.min(4);
        parts.push((Table { length: keep, ..*t }, src.read(t.offset, keep)?));
    }
    parts.sort_by_key(|(t, _)| t.tag);
    let n = parts.len();
    let mut pow = 1usize;
    let mut sel = 0u16;
    while pow * 2 <= n {
        pow *= 2;
        sel += 1;
    }
    let search = pow * 16;
    let mut out = Vec::new();
    out.extend_from_slice(&TRUE_V1);
    for v in [n, search, usize::from(sel), n * 16 - search] {
        out.extend_from_slice(&u16::try_from(v).ok()?.to_be_bytes());
    }
    let mut at = 12 + 16 * n;
    for (t, bytes) in &parts {
        out.extend_from_slice(&t.tag);
        out.extend_from_slice(&t.checksum.to_be_bytes());
        out.extend_from_slice(&u32::try_from(at).ok()?.to_be_bytes());
        out.extend_from_slice(&u32::try_from(bytes.len()).ok()?.to_be_bytes());
        at += bytes.len().next_multiple_of(4);
    }
    for (_, bytes) in &parts {
        out.extend_from_slice(bytes);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    Some(out)
}

/// What [`why`] finds in a file the index lists in-process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileWhy {
    /// FONT-3: neither an sfnt nor a collection.
    NotSfnt,
    /// FONT-4: a collection with a font count of 0 or above 256 (or a directory that cannot be read).
    Collection,
    /// Each face's directory offset and every rule that refuses it (empty: accepted), and whether
    /// the faces' blobs, with FONT-6 item 5 disregarded, would exceed [`MAX_FILE_BLOBS`]
    /// (FONT-INV-3) or could not be made.
    Faces {
        faces: Vec<(u64, Vec<Refusal>)>,
        blobs_over: bool,
    },
}

impl FileWhy {
    /// Whether FONT-6 item 5 alone leaves the file in-process: some face is refused, every
    /// refusal of every face is item 5, and without item 5 the file's blobs fit (FONT-INV-5
    /// item 3's build S selects these files).
    pub fn item5_alone(&self) -> bool {
        match self {
            FileWhy::Faces { faces, blobs_over } => {
                !blobs_over
                    && faces.iter().any(|(_, r)| !r.is_empty())
                    && faces
                        .iter()
                        .flat_map(|(_, r)| r)
                        .all(|r| matches!(r, Refusal::Refused(_)))
            }
            _ => false,
        }
    }
}

/// Why the face rules leave `src` in-process, face by face (diagnostics: the same rules as
/// [`file_faces`], with every refusing rule named).
pub fn why(src: &dyn Source) -> FileWhy {
    let Some(offsets) = face_offsets(src) else {
        let tag = src.read(0, 4.min(src.size()));
        return if tag.as_deref() == Some(TTCF.as_slice()) {
            FileWhy::Collection
        } else {
            FileWhy::NotSfnt
        };
    };
    let faces: Vec<(u64, Vec<Refusal>)> = offsets.iter().map(|&o| (o, refusals(src, o))).collect();
    // a shared directory's blob is copied once per face that names it (as `face_blobs` charges)
    let total = offsets.iter().try_fold(0u64, |t, o| {
        let l = examine(src, *o, false, false)
            .ok()
            .and_then(|f| blob_len(&f))?;
        t.checked_add(l)
    });
    FileWhy::Faces {
        faces,
        blobs_over: total.is_none_or(|t| t > MAX_FILE_BLOBS),
    }
}

/// A file's faces for the face cache and the index's type 1 entries: the number of faces it
/// declares and each face's blob; `None`: the file stays in-process (FONT-3 to FONT-6).
/// `budget` is the build's shared copy allowance ([`Budget`]).
pub fn file_faces(src: &dyn Source, budget: &Budget) -> Option<(u32, Vec<Vec<u8>>)> {
    let offsets = face_offsets(src)?;
    let declared = u32::try_from(offsets.len()).ok()?;
    let blobs = face_blobs(src, &offsets, budget)?
        .into_iter()
        .collect::<Option<Vec<_>>>()?;
    Some((declared, blobs))
}

/// The bytes all blobs of one build may take, shared by its threads and charged before each copy
/// is read. Once a charge fails the build is over its cap and is not written.
#[derive(Debug)]
pub struct Budget {
    left: AtomicU64,
    over: AtomicBool,
}

impl Budget {
    pub fn new(bytes: u64) -> Budget {
        Budget {
            left: AtomicU64::new(bytes),
            over: AtomicBool::new(false),
        }
    }

    /// Take `n` bytes; `false` (and the budget is over) when fewer are left.
    pub fn charge(&self, n: u64) -> bool {
        let mut cur = self.left.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_sub(n) else {
                self.over.store(true, Ordering::Relaxed);
                return false;
            };
            match self
                .left
                .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }

    /// A charge failed.
    pub fn over(&self) -> bool {
        self.over.load(Ordering::Relaxed)
    }

    /// What is left.
    pub fn left(&self) -> u64 {
        self.left.load(Ordering::Relaxed)
    }
}

/// A source whose reads are charged to a build's read budget before they are made:
/// a hostile file cannot make a build read more than the budget, however its tables overlap. A
/// read the budget cannot pay for fails, and the budget is then over (the build is not written).
pub struct Charged<'a> {
    pub src: &'a dyn Source,
    pub budget: &'a Budget,
}

impl Source for Charged<'_> {
    fn size(&self) -> u64 {
        self.src.size()
    }

    fn read(&self, off: u64, len: u64) -> Option<Vec<u8>> {
        if !self.budget.charge(len) {
            return None;
        }
        self.src.read(off, len)
    }
}

/// The blob of each face at `offsets` (`None` for a face FONT-6 refuses); `None` when the
/// file's blobs together would exceed [`MAX_FILE_BLOBS`] or the build's `budget` runs out, both
/// checked before each copy is read. A directory offset several faces share is checked and read
/// once.
pub fn face_blobs(
    src: &dyn Source,
    offsets: &[u64],
    budget: &Budget,
) -> Option<Vec<Option<Vec<u8>>>> {
    let mut left = MAX_FILE_BLOBS;
    let mut seen: Vec<(u64, Option<Vec<u8>>)> = Vec::new();
    let mut out = Vec::with_capacity(offsets.len());
    for &o in offsets {
        let known = seen.iter().find(|(s, _)| *s == o).map(|(_, b)| b.clone());
        let b = match known {
            Some(b) => {
                if let Some(b) = &b {
                    let n = b.len() as u64;
                    left = left.checked_sub(n)?;
                    if !budget.charge(n) {
                        return None;
                    }
                }
                b
            }
            None => {
                let b = match accept(src, o) {
                    None => None,
                    Some(face) => {
                        let n = blob_len(&face)?;
                        left = left.checked_sub(n)?;
                        if !budget.charge(n) {
                            return None;
                        }
                        blob(src, &face)
                    }
                };
                seen.push((o, b.clone()));
                b
            }
        };
        out.push(b);
    }
    Some(out)
}

/// The size [`blob`] gives for this face, without reading its tables (FONT-11a's sum).
fn blob_len(face: &Face) -> Option<u64> {
    let tables = &face.tables;
    let mut lens: Vec<u64> = Vec::with_capacity(5);
    for tag in WHOLE {
        lens.push(tables.iter().find(|t| t.tag == tag)?.length);
    }
    lens.push(face.name.len() as u64);
    if let Some(t) = tables.iter().find(|t| t.tag == CFF) {
        lens.push(t.length.min(4));
    }
    let head = 12 + 16 * lens.len() as u64;
    lens.iter()
        .try_fold(head, |at, l| at.checked_add(l.checked_next_multiple_of(4)?))
}
