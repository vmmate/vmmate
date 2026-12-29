//! The one reader of a Windows Installer package (an OLE compound file, [MS-CFB]) in this
//! crate: its summary information (`\x05SummaryInformation`, [MS-OLEPS]: Subject, Author,
//! Template, Revision Number, the authoring tool) and its `Property` table (ProductName,
//! ProductVersion, Manufacturer, through `_StringPool` and `_StringData`), read without loading
//! the file. inspect.rs (facts for Will it run?) and intel.rs (installer intel) both use it.
//!
//! The reader is lazy: it reads the header, the directory entries of the root storage's children
//! (a walk of its red-black tree from entry 0, never into a substorage), the FAT sectors the
//! chains it follows pass through, and only the bytes of the streams it needs, wherever they sit
//! in the file (many MSIs keep their directory and FAT at the end, past the inspected head). Of
//! `_StringData` it reads only the Property keys of the right length and their values. Every
//! read is bounded by the file's length and a total budget ([`READ_BUDGET`]); chains are walked
//! with a step cap and refused when they come back to a sector; counts, sizes and string lengths
//! are capped. Nothing outside the file is named or opened.

use std::collections::{HashMap, HashSet};

/// Total bytes one read of a package may read from the file.
pub const READ_BUDGET: u64 = 4 << 20;
/// Largest summary stream accepted (real ones are under 2 KiB).
const MAX_STREAM: u64 = 64 << 10;
/// Strings of the string pool looked at (4 bytes each in the pool, after its 4-byte header).
const MAX_STRINGS: u64 = 1 << 18;
/// Largest `Property` table read (real ones are a few KiB).
const MAX_TABLE: u64 = 256 << 10;
/// Largest `_StringData` located (only the wanted strings are read from it).
const MAX_STRING_DATA: u64 = 64 << 20;
/// Most directory sectors walked.
const MAX_DIR_SECTORS: usize = 1024;
/// Most directory entries visited in the root's tree.
const MAX_DIR_ENTRIES: usize = 8192;
/// Most sectors of the root's mini stream walked to reach a stream's mini sectors.
const MAX_MINI_STREAM_SECTORS: u64 = 1 << 16;
/// Most DIFAT sectors followed (each maps 127 or 1023 FAT sectors).
const MAX_DIFAT_SECTORS: u32 = 1 << 12;
/// FAT sectors kept decoded at once.
const MAX_FAT_CACHE: usize = 64;
/// Most properties looked at in the summary property set.
const MAX_PROPERTIES: u32 = 256;
/// Longest string read (bytes; the caller cleans and caps what it keeps).
const MAX_TEXT: usize = 4096;

pub(crate) const MAGIC: &[u8; 8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
const MAX_REG_SECT: u32 = 0xFFFF_FFFA;
const END_OF_CHAIN: u32 = 0xFFFF_FFFE;
const NO_STREAM: u32 = 0xFFFF_FFFF;
const SUMMARY_NAME: &str = "\u{5}SummaryInformation";
const POOL_NAME: &str = "!_StringPool";
const DATA_NAME: &str = "!_StringData";
const PROPERTY_NAME: &str = "!Property";
/// FMTID_SummaryInformation, F29F85E0-4FF9-1068-AB91-08002B27B3D9, as stored.
const FMTID_SUMMARY: [u8; 16] = [
    0xe0, 0x85, 0x9f, 0xf2, 0xf9, 0x4f, 0x68, 0x10, 0xab, 0x91, 0x08, 0x00, 0x2b, 0x27, 0xb3, 0xd9,
];
/// {000C1084-0000-0000-C000-000000000046}, the class of a Windows Installer package (a patch,
/// a transform, a Word or Outlook file has another).
pub const MSI_CLSID: [u8; 16] = [
    0x84, 0x10, 0x0c, 0x00, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46,
];

const PID_CODEPAGE: u32 = 1;
const PID_SUBJECT: u32 = 3;
const PID_AUTHOR: u32 = 4;
const PID_TEMPLATE: u32 = 7;
const PID_REVNUMBER: u32 = 9;
const PID_APPNAME: u32 = 18;
const VT_I2: u16 = 2;
const VT_LPSTR: u16 = 0x1e;
const VT_LPWSTR: u16 = 0x1f;

/// What an MSI's summary information says (raw text: the caller cleans it before showing it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Subject: the product name ("Inkscape", "Google Chrome Installer").
    pub subject: Option<String>,
    /// Author: the manufacturer.
    pub author: Option<String>,
    /// The platform from Template ("Intel;1033" -> "x86", "x64;1033" -> "x64").
    pub platform: Option<&'static str>,
    /// Revision Number: the package code (a GUID naming this exact package).
    pub package_code: Option<String>,
}

/// What a package says about itself: its root's class, its summary and its Property table (raw
/// text: the caller cleans it).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Package {
    /// The root storage's class: [`MSI_CLSID`] for an installer package, zero when unset.
    pub clsid: [u8; 16],
    pub summary: Option<Summary>,
    /// The summary's authoring tool (`WiX Toolset (4.0.4.0)`).
    pub app: Option<String>,
    pub product_name: Option<String>,
    pub product_version: Option<String>,
    pub manufacturer: Option<String>,
}

impl Package {
    /// A class other than an installer package's (a patch, a transform, a document); an unset
    /// class is not one.
    pub fn other_class(&self) -> bool {
        self.clsid != [0; 16] && self.clsid != MSI_CLSID
    }
}

/// The summary information of the compound file `read_at` reads (`read_at(offset, buf)` fills
/// `buf` from `offset` and says whether it could; `len` is the file's length). `None`: not a
/// compound file, no summary stream, or something about it is malformed or over a cap.
pub fn summary(read_at: &mut dyn FnMut(u64, &mut [u8]) -> bool, len: u64) -> Option<Summary> {
    let mut c = Cfb::open(read_at, len)?;
    let root = c.entry(0).filter(|e| e.kind == 5)?;
    let [(start, size)] = c.find(&root, [SUMMARY_NAME]);
    let stream = c.whole(start?, size, MAX_STREAM, &root)?;
    parse_summary(&stream).map(|(s, _)| s)
}

/// [`summary`] over bytes in memory (a whole file, or its start: sectors past the end are
/// unreadable and the answer is then `None`).
pub fn summary_of(data: &[u8]) -> Option<Summary> {
    summary(&mut slice_reader(data), data.len() as u64)
}

/// The package `read_at` reads (as [`summary`]): `None` when it is not a compound file with a
/// root storage at entry 0; a stream that is missing, malformed or over a cap leaves its fields
/// `None`. The summary is read first, so a package whose tables pass the budget keeps it.
pub fn package(read_at: &mut dyn FnMut(u64, &mut [u8]) -> bool, len: u64) -> Option<Package> {
    let mut c = Cfb::open(read_at, len)?;
    let root = c.entry(0).filter(|e| e.kind == 5)?;
    let [summ, pool, data, prop] =
        c.find(&root, [SUMMARY_NAME, POOL_NAME, DATA_NAME, PROPERTY_NAME]);
    let mut p = Package {
        clsid: root.clsid,
        ..Package::default()
    };
    if let Some((s, app)) = summ
        .0
        .and_then(|start| c.whole(start, summ.1, MAX_STREAM, &root))
        .and_then(|s| parse_summary(&s))
    {
        p.summary = Some(s);
        p.app = app;
    }
    if let (Some(pool_start), Some(data_start), Some(prop_start)) = (pool.0, data.0, prop.0)
        && let Some([name, version, maker]) = c.properties(
            &root,
            (pool_start, pool.1),
            (data_start, data.1),
            (prop_start, prop.1),
            ["ProductName", "ProductVersion", "Manufacturer"],
        )
    {
        p.product_name = name;
        p.product_version = version;
        p.manufacturer = maker;
    }
    Some(p)
}

/// [`package`] over bytes in memory.
pub fn package_of(data: &[u8]) -> Option<Package> {
    package(&mut slice_reader(data), data.len() as u64)
}

fn slice_reader(data: &[u8]) -> impl FnMut(u64, &mut [u8]) -> bool + '_ {
    |off: u64, buf: &mut [u8]| {
        let Ok(off) = usize::try_from(off) else {
            return false;
        };
        match off
            .checked_add(buf.len())
            .and_then(|end| data.get(off..end))
        {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    }
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(o..o.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(o..o.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(o..o.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// A directory entry.
struct Entry {
    name: Option<String>,
    kind: u8,
    left: u32,
    right: u32,
    child: u32,
    start: u32,
    size: u64,
    clsid: [u8; 16],
}

/// Where a stream's bytes are: its regular sectors, or its mini sectors and the root's mini
/// stream sectors they sit in.
struct Located {
    size: u64,
    units: Vec<u32>,
    root: Option<Vec<u32>>,
}

struct Cfb<'a> {
    read_at: &'a mut dyn FnMut(u64, &mut [u8]) -> bool,
    len: u64,
    /// Sector size as a shift: 9 (512 bytes, version 3) or 12 (4096, version 4).
    shift: u32,
    budget: u64,
    num_fat: u32,
    first_dir: u32,
    first_mini_fat: u32,
    num_mini_fat: u32,
    next_difat: u32,
    difat_left: u32,
    /// FAT sector locations known so far (the header's 109, then the DIFAT chain's).
    difat: Vec<u32>,
    difat_seen: HashSet<u32>,
    fat: HashMap<u32, Vec<u32>>,
    /// The directory chain's sectors walked so far (a loop or the chain's end stops the walk),
    /// and the ones read.
    dir: Vec<u32>,
    dir_seen: HashSet<u32>,
    dir_done: bool,
    dir_sectors: HashMap<u32, Vec<u8>>,
}

impl<'a> Cfb<'a> {
    fn open(read_at: &'a mut dyn FnMut(u64, &mut [u8]) -> bool, len: u64) -> Option<Cfb<'a>> {
        let mut h = [0u8; 512];
        if len < 512 || !read_at(0, &mut h) || !h.starts_with(MAGIC) {
            return None;
        }
        if u16_at(&h, 28)? != 0xfffe {
            return None;
        }
        let shift = match (u16_at(&h, 26)?, u16_at(&h, 30)?) {
            (3, 9) => 9,
            (4, 12) => 12,
            _ => return None,
        };
        // 64-byte mini sectors under a 4096-byte cutoff: the only layout the format allows
        if u16_at(&h, 32)? != 6 || u32_at(&h, 56)? != 4096 {
            return None;
        }
        let sectors = (len >> shift).saturating_sub(1);
        let num_fat = u32_at(&h, 44)?;
        let num_difat = u32_at(&h, 72)?;
        if u64::from(num_fat) > sectors || num_difat > MAX_DIFAT_SECTORS {
            return None;
        }
        let difat = (0..109)
            .map_while(|i| u32_at(&h, 76 + 4 * i))
            .take(num_fat.min(109) as usize)
            .collect();
        Some(Cfb {
            read_at,
            len,
            shift,
            budget: READ_BUDGET.saturating_sub(512),
            num_fat,
            first_dir: u32_at(&h, 48)?,
            first_mini_fat: u32_at(&h, 60)?,
            num_mini_fat: u32_at(&h, 64)?,
            next_difat: u32_at(&h, 68)?,
            difat_left: num_difat,
            difat,
            difat_seen: HashSet::new(),
            fat: HashMap::new(),
            dir: Vec::new(),
            dir_seen: HashSet::new(),
            dir_done: false,
            dir_sectors: HashMap::new(),
        })
    }

    fn sector_size(&self) -> u64 {
        1 << self.shift
    }

    /// `n` bytes at `off`, inside the file and the read budget.
    fn bytes(&mut self, off: u64, n: u64) -> Option<Vec<u8>> {
        if n > self.budget || off.checked_add(n)? > self.len {
            return None;
        }
        self.budget -= n;
        let mut b = vec![0u8; usize::try_from(n).ok()?];
        (self.read_at)(off, &mut b).then_some(b)
    }

    fn sector_offset(&self, sid: u32) -> u64 {
        (u64::from(sid) + 1) << self.shift
    }

    /// One whole regular sector.
    fn sector(&mut self, sid: u32) -> Option<Vec<u8>> {
        if sid >= MAX_REG_SECT {
            return None;
        }
        self.bytes(self.sector_offset(sid), self.sector_size())
    }

    /// Where FAT sector `idx` is, following the DIFAT chain as far as needed.
    fn fat_sector(&mut self, idx: u32) -> Option<u32> {
        if idx >= self.num_fat {
            return None;
        }
        while self.difat.len() <= idx as usize {
            if self.difat_left == 0
                || self.next_difat >= MAX_REG_SECT
                || !self.difat_seen.insert(self.next_difat)
            {
                return None;
            }
            self.difat_left -= 1;
            let s = self.sector(self.next_difat)?;
            let per = (self.sector_size() / 4 - 1) as usize;
            let want = (self.num_fat as usize).saturating_sub(self.difat.len());
            self.difat
                .extend((0..per).map_while(|i| u32_at(&s, 4 * i)).take(want));
            self.next_difat = u32_at(&s, 4 * per)?;
        }
        self.difat.get(idx as usize).copied()
    }

    /// The FAT entry for `sid`: the next sector of its chain.
    fn next(&mut self, sid: u32) -> Option<u32> {
        let per = (self.sector_size() / 4) as u32;
        let fs = self.fat_sector(sid / per)?;
        if !self.fat.contains_key(&fs) {
            let b = self.sector(fs)?;
            if self.fat.len() >= MAX_FAT_CACHE {
                self.fat.clear();
            }
            let entries = (0..per as usize).map_while(|i| u32_at(&b, 4 * i)).collect();
            self.fat.insert(fs, entries);
        }
        self.fat.get(&fs)?.get((sid % per) as usize).copied()
    }

    /// The first `count` sectors of the chain starting at `start` (fewer when it ends sooner;
    /// `None` when it comes back to a sector or leaves the file).
    fn chain(&mut self, start: u32, count: u64) -> Option<Vec<u32>> {
        let mut v = Vec::new();
        let mut seen = HashSet::new();
        let mut s = start;
        while (v.len() as u64) < count && s != END_OF_CHAIN {
            if s >= MAX_REG_SECT || !seen.insert(s) {
                return None;
            }
            v.push(s);
            if (v.len() as u64) < count {
                s = self.next(s)?;
            }
        }
        Some(v)
    }

    /// Directory entry `id`, walking the directory chain as far as it sits.
    fn entry(&mut self, id: u32) -> Option<Entry> {
        let per = (self.sector_size() / 128) as usize;
        let idx = id as usize / per;
        if idx >= MAX_DIR_SECTORS {
            return None;
        }
        while self.dir.len() <= idx {
            if self.dir_done {
                return None;
            }
            let s = match self.dir.last() {
                None => self.first_dir,
                Some(&last) => self.next(last)?,
            };
            if s >= MAX_REG_SECT || !self.dir_seen.insert(s) {
                self.dir_done = true;
                return None;
            }
            self.dir.push(s);
        }
        let sid = self.dir[idx];
        if !self.dir_sectors.contains_key(&sid) {
            let b = self.sector(sid)?;
            self.dir_sectors.insert(sid, b);
        }
        let at = (id as usize % per) * 128;
        let e = self.dir_sectors.get(&sid)?.get(at..at + 128)?;
        Some(Entry {
            name: entry_name(e),
            kind: e[66],
            left: u32_at(e, 68)?,
            right: u32_at(e, 72)?,
            child: u32_at(e, 76)?,
            start: u32_at(e, 116)?,
            // version 3 files may leave garbage in the size's high half
            size: if self.shift == 9 {
                u64::from(u32_at(e, 120)?)
            } else {
                u64_at(e, 120)?
            },
            clsid: e.get(80..96)?.try_into().ok()?,
        })
    }

    /// The (start, size) of each named stream among the root's children: a walk of the root's
    /// red-black tree (left and right siblings; never into a substorage), each entry once, at
    /// most [`MAX_DIR_ENTRIES`] of them, ending once every name is found.
    fn find<const N: usize>(&mut self, root: &Entry, names: [&str; N]) -> [(Option<u32>, u64); N] {
        let mut found = [(None, 0); N];
        let mut seen = HashSet::new();
        let mut todo = vec![root.child];
        while let Some(id) = todo.pop() {
            if id == 0 || id >= MAX_REG_SECT || seen.len() >= MAX_DIR_ENTRIES || !seen.insert(id) {
                continue;
            }
            let Some(e) = self.entry(id) else {
                continue;
            };
            if e.kind == 2
                && let Some(i) = names.iter().position(|&n| e.name.as_deref() == Some(n))
                && found[i].0.is_none()
            {
                found[i] = (Some(e.start), e.size);
                if found.iter().all(|f| f.0.is_some()) {
                    break;
                }
            }
            todo.extend([e.left, e.right].into_iter().filter(|&x| x != NO_STREAM));
        }
        found
    }

    /// Where the `size` bytes of the stream starting at `start` are (`None` over `max`).
    fn locate(&mut self, start: u32, size: u64, max: u64, root: &Entry) -> Option<Located> {
        if size > max {
            return None;
        }
        let ss = self.sector_size();
        if size >= 4096 {
            let n = size.div_ceil(ss);
            let units = self.chain(start, n)?;
            return (units.len() as u64 == n).then_some(Located {
                size,
                units,
                root: None,
            });
        }
        let n = size.div_ceil(64) as usize;
        let per = ss / 4;
        let mut mini_fat: Vec<u32> = Vec::new();
        let mut mini_fat_sectors: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut units = Vec::with_capacity(n);
        let mut seen = HashSet::new();
        let mut m = start;
        while units.len() < n {
            if m >= MAX_REG_SECT || u64::from(m) * 64 >= root.size || !seen.insert(m) {
                return None;
            }
            units.push(m);
            if units.len() == n {
                break;
            }
            let idx = u64::from(m) / per;
            if idx >= u64::from(self.num_mini_fat) {
                return None;
            }
            if mini_fat.len() as u64 <= idx {
                mini_fat = self.chain(self.first_mini_fat, idx + 1)?;
            }
            let fs = *mini_fat.get(usize::try_from(idx).ok()?)?;
            let b = match mini_fat_sectors.entry(fs) {
                std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => v.insert(self.sector(fs)?),
            };
            m = u32_at(b, usize::try_from(4 * (u64::from(m) % per)).ok()?)?;
        }
        // the root's mini stream, as far as the last mini sector of this stream
        let last = u64::from(units.iter().max().copied().unwrap_or(0));
        let need = last * 64 / ss + 1;
        if need > MAX_MINI_STREAM_SECTORS {
            return None;
        }
        let rs = self.chain(root.start, need)?;
        (rs.len() as u64 == need).then_some(Located {
            size,
            units,
            root: Some(rs),
        })
    }

    /// `n` bytes of a located stream from `off`.
    fn read(&mut self, s: &Located, off: u64, n: u64) -> Option<Vec<u8>> {
        let end = off.checked_add(n)?;
        if end > s.size {
            return None;
        }
        let ss = self.sector_size();
        let unit = if s.root.is_some() { 64 } else { ss };
        let mut out = Vec::with_capacity(usize::try_from(n).ok()?);
        let mut pos = off;
        while pos < end {
            let u = *s.units.get(usize::try_from(pos / unit).ok()?)?;
            let within = pos % unit;
            let take = (unit - within).min(end - pos);
            let at = match &s.root {
                None => self.sector_offset(u) + within,
                Some(root) => {
                    let p = u64::from(u) * 64 + within;
                    self.sector_offset(*root.get(usize::try_from(p / ss).ok()?)?) + p % ss
                }
            };
            out.extend_from_slice(&self.bytes(at, take)?);
            pos += take;
        }
        Some(out)
    }

    /// A whole stream of at most `max` bytes.
    fn whole(&mut self, start: u32, size: u64, max: u64, root: &Entry) -> Option<Vec<u8>> {
        let s = self.locate(start, size, max, root)?;
        self.read(&s, 0, size)
    }

    /// The values of the Property rows named `keys`. The table holds string ids into the pool (2
    /// bytes each, or 3 when the pool's code-page word has its top bit set), one column after
    /// the other. Of the string data only the keys of a wanted length and their values are read.
    fn properties<const N: usize>(
        &mut self,
        root: &Entry,
        pool: (u32, u64),
        data: (u32, u64),
        prop: (u32, u64),
        keys: [&str; N],
    ) -> Option<[Option<String>; N]> {
        let pool = self.whole(pool.0, pool.1, 4 + 4 * MAX_STRINGS, root)?;
        let table = self.whole(prop.0, prop.1, MAX_TABLE, root)?;
        let data = self.locate(data.0, data.1, MAX_STRING_DATA, root)?;
        let head = u32_at(&pool, 0)?;
        let codepage = u16::try_from(head & 0x7fff_ffff).unwrap_or(u16::MAX);
        let rs = if head & 0x8000_0000 != 0 { 3 } else { 2 };
        let rows = table.len() / (2 * rs);
        let id = |row: usize, col: usize| -> Option<u32> {
            let o = (col * rows + row) * rs;
            let b = table.get(o..o + rs)?;
            Some(
                u32::from(b[0])
                    | u32::from(b[1]) << 8
                    | if rs == 3 { u32::from(b[2]) << 16 } else { 0 },
            )
        };
        let wanted: HashSet<u32> = (0..rows)
            .flat_map(|r| [id(r, 0), id(r, 1)])
            .flatten()
            .collect();
        let spans = string_spans(&pool, &wanted);
        let mut out: [Option<String>; N] = std::array::from_fn(|_| None);
        for row in 0..rows {
            let Some(&(koff, klen)) = id(row, 0).and_then(|k| spans.get(&k)) else {
                continue;
            };
            if !keys
                .iter()
                .zip(&out)
                .any(|(k, o)| o.is_none() && k.len() as u64 == klen)
            {
                continue;
            }
            let Some(key) = self.read(&data, koff, klen) else {
                continue;
            };
            let Some(i) = keys.iter().position(|k| k.as_bytes() == key) else {
                continue;
            };
            if out[i].is_some() {
                continue;
            }
            let Some(&(voff, vlen)) = id(row, 1).and_then(|v| spans.get(&v)) else {
                continue;
            };
            out[i] = self
                .read(&data, voff, vlen.min(MAX_TEXT as u64))
                .and_then(|v| decode(&v, codepage))
                .filter(|v| !v.trim().is_empty());
        }
        Some(out)
    }
}

/// (offset into the string data, length) of each string id in `wanted`. After its 4-byte
/// header (the code page) the pool holds a (length, reference count) pair of u16s per id from 1;
/// a string of 64 KiB or more takes two pairs, (0, high word of the length) and then (low word,
/// count), and an unused id is (0, 0) ([MS-MSI] string pool; Wine writes the same layout).
fn string_spans(pool: &[u8], wanted: &HashSet<u32>) -> HashMap<u32, (u64, u64)> {
    let mut out = HashMap::new();
    let w = |i: usize| u16_at(pool, 4 + 2 * i).map(u64::from);
    let mut i = 0usize;
    let mut id = 1u32;
    let mut pos = 0u64;
    while u64::from(id) <= MAX_STRINGS && out.len() < wanted.len() {
        let (Some(len0), Some(refs)) = (w(i), w(i + 1)) else {
            break;
        };
        let len = if len0 == 0 && refs != 0 {
            let Some(lo) = w(i + 2) else {
                break;
            };
            i += 4;
            (refs << 16) | lo
        } else {
            i += 2;
            len0
        };
        if wanted.contains(&id) {
            out.insert(id, (pos, len));
        }
        pos += len;
        id += 1;
    }
    out
}

/// A directory entry's name (UTF-16LE; its length field counts bytes with the terminator), an
/// MSI table's packed name unpacked (`!Property`).
fn entry_name(e: &[u8]) -> Option<String> {
    let n = u16_at(e, 64)? as usize;
    if !(2..=64).contains(&n) || !n.is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = e
        .get(..n - 2)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    decode_name(&units)
}

fn mime(c: u32) -> char {
    match c {
        0..=9 => char::from(b'0' + c as u8),
        10..=35 => char::from(b'A' + (c - 10) as u8),
        36..=61 => char::from(b'a' + (c - 36) as u8),
        62 => '.',
        _ => '_',
    }
}

/// An MSI stream name as text: a table's leading U+4840 becomes `!`, the packed characters (two
/// per code unit in U+3800..U+47FF, one in U+4800..U+483F) are unpacked (Wine's
/// `decode_streamname`); anything else is UTF-16 (`None` for an unpaired surrogate).
pub(crate) fn decode_name(n: &[u16]) -> Option<String> {
    let mut s = String::new();
    for c in char::decode_utf16(n.iter().copied()) {
        let c = c.ok()?;
        match c as u32 {
            0x4840 => s.push('!'),
            u @ 0x4800..=0x483f => s.push(mime(u - 0x4800)),
            u @ 0x3800..=0x47ff => {
                let v = u - 0x3800;
                s.push(mime(v & 0x3f));
                s.push(mime((v >> 6) & 0x3f));
            }
            _ => s.push(c),
        }
    }
    Some(s)
}

/// The summary property set ([MS-OLEPS] PropertySetStream, its first set) and its AppName.
fn parse_summary(b: &[u8]) -> Option<(Summary, Option<String>)> {
    if u16_at(b, 0)? != 0xfffe || u32_at(b, 24)? == 0 || b.get(28..44)? != FMTID_SUMMARY {
        return None;
    }
    let set = u32_at(b, 44)? as usize;
    let set_size = u32_at(b, set)? as usize;
    let set = b.get(set..set.checked_add(set_size)?)?;
    let count = u32_at(set, 4)?;
    if count > MAX_PROPERTIES {
        return None;
    }
    let mut props: Vec<(u32, usize)> = Vec::new();
    for i in 0..count as usize {
        props.push((u32_at(set, 8 + 8 * i)?, u32_at(set, 12 + 8 * i)? as usize));
    }
    let codepage = props
        .iter()
        .find(|(p, _)| *p == PID_CODEPAGE)
        .and_then(|&(_, o)| {
            (u16_at(set, o)? == VT_I2).then_some(())?;
            u16_at(set, o.checked_add(4)?)
        })
        .unwrap_or(1252);
    let text = |pid: u32| -> Option<String> {
        let &(_, o) = props.iter().find(|(p, _)| *p == pid)?;
        string_at(set, o, codepage)
    };
    let platform = text(PID_TEMPLATE).and_then(|t| {
        let p = t.split([';', ',']).next()?.trim().to_ascii_lowercase();
        match p.as_str() {
            "intel" | "" => Some("x86"),
            "x64" | "amd64" => Some("x64"),
            "arm64" => Some("arm64"),
            "intel64" => Some("ia64"),
            "arm" => Some("arm32"),
            _ => None,
        }
    });
    Some((
        Summary {
            subject: text(PID_SUBJECT),
            author: text(PID_AUTHOR),
            platform,
            package_code: text(PID_REVNUMBER),
        },
        text(PID_APPNAME),
    ))
}

/// A VT_LPSTR (in the set's code page) or VT_LPWSTR value at `o`, up to its first NUL.
fn string_at(set: &[u8], o: usize, codepage: u16) -> Option<String> {
    let vt = u16_at(set, o)?;
    let n = u32_at(set, o.checked_add(4)?)? as usize;
    let data = o.checked_add(8)?;
    match vt {
        VT_LPSTR => {
            let raw = set.get(data..data.checked_add(n.min(MAX_TEXT))?)?;
            decode(raw.split(|&c| c == 0).next()?, codepage)
        }
        VT_LPWSTR => {
            let raw = set.get(data..data.checked_add(n.min(MAX_TEXT / 2) * 2)?)?;
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .take_while(|&u| u != 0)
                .collect();
            Some(String::from_utf16_lossy(&units))
        }
        _ => None,
    }
}

/// Windows-1252's 0x80..=0x9F (the rest of its upper half is Latin-1).
const CP1252_HIGH: [char; 32] = [
    '\u{20ac}', '\u{fffd}', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02c6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{fffd}', '\u{017d}', '\u{fffd}',
    '\u{fffd}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}', '\u{0153}', '\u{fffd}', '\u{017e}', '\u{0178}',
];

/// Text in `codepage`: UTF-8 (65001), Windows-1252 (1252, or 0: a package's neutral code
/// page) and Latin-1 (28591); any other code page only when the text is plain ASCII (a
/// multi-byte code page read as another would show a wrong name).
fn decode(raw: &[u8], codepage: u16) -> Option<String> {
    match codepage {
        65001 => Some(String::from_utf8_lossy(raw).into_owned()),
        0 | 1252 => Some(
            raw.iter()
                .map(|&b| match b {
                    0x80..=0x9f => CP1252_HIGH
                        .get(usize::from(b - 0x80))
                        .copied()
                        .unwrap_or('\u{fffd}'),
                    _ => char::from(b),
                })
                .collect(),
        ),
        28591 => Some(raw.iter().map(|&b| char::from(b)).collect()),
        _ => raw
            .is_ascii()
            .then(|| raw.iter().map(|&b| char::from(b)).collect()),
    }
}
