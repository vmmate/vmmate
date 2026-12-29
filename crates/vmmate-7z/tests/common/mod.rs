//! Test helpers: a minimal 7z archive writer (headers assembled by hand), temp dirs,
//! a deterministic PRNG and SHA-256 (no external crates).

#![allow(
    dead_code,
    reason = "shared by several test binaries; each uses only some helpers"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub use vmmate_7z::crc32::crc32;

pub const COPY: &[u8] = &[0x00];
pub const LZMA: &[u8] = &[0x03, 0x01, 0x01];
pub const LZMA2: &[u8] = &[0x21];
pub const BCJ: &[u8] = &[0x03, 0x03, 0x01, 0x03];
pub const DELTA: &[u8] = &[0x03];
pub const AES: &[u8] = &[0x06, 0xF1, 0x07, 0x01];
pub const PPMD: &[u8] = &[0x03, 0x04, 0x01];

pub fn num(out: &mut Vec<u8>, v: u64) {
    let mut first = 0u8;
    let mut mask = 0x80u8;
    let mut i = 0;
    while i < 8 {
        if v < (1u64 << (7 * (i + 1))) {
            first |= (v >> (8 * i)) as u8;
            break;
        }
        first |= mask;
        mask >>= 1;
        i += 1;
    }
    out.push(first);
    for k in 0..i {
        out.push((v >> (8 * k)) as u8);
    }
}

#[derive(Clone)]
pub struct CoderSpec {
    pub id: Vec<u8>,
    pub props: Vec<u8>,
    pub num_in: u64,
}

pub fn coder(id: &[u8], props: &[u8]) -> CoderSpec {
    CoderSpec {
        id: id.to_vec(),
        props: props.to_vec(),
        num_in: 1,
    }
}

#[derive(Clone)]
pub struct FolderSpec {
    pub coders: Vec<CoderSpec>,
    /// (in_index, out_index)
    pub bind_pairs: Vec<(u64, u64)>,
    /// Packed input indices (only written when more than one).
    pub packed: Vec<u64>,
    pub pack_streams: Vec<Vec<u8>>,
    pub unpack_sizes: Vec<u64>,
    /// Sizes and CRCs of the files stored in this folder, in order.
    pub substreams: Vec<(u64, u32)>,
}

impl FolderSpec {
    /// One coder over one pack stream (Copy / LZMA / LZMA2).
    pub fn simple(c: CoderSpec, packed: Vec<u8>, files: &[&[u8]]) -> Self {
        let total: u64 = files.iter().map(|f| f.len() as u64).sum();
        FolderSpec {
            coders: vec![c],
            bind_pairs: vec![],
            packed: vec![0],
            pack_streams: vec![packed],
            unpack_sizes: vec![total],
            substreams: files.iter().map(|f| (f.len() as u64, crc32(f))).collect(),
        }
    }
}

#[derive(Clone)]
pub enum Kind {
    /// Data in the next free substream.
    Data,
    EmptyFile,
    Dir,
}

#[derive(Clone)]
pub struct FileSpec {
    pub name: String,
    pub kind: Kind,
    pub attrib: Option<u32>,
}

pub fn file(name: &str) -> FileSpec {
    FileSpec {
        name: name.into(),
        kind: Kind::Data,
        attrib: None,
    }
}
pub fn empty(name: &str) -> FileSpec {
    FileSpec {
        name: name.into(),
        kind: Kind::EmptyFile,
        attrib: None,
    }
}
pub fn dir(name: &str) -> FileSpec {
    FileSpec {
        name: name.into(),
        kind: Kind::Dir,
        attrib: Some(0x10),
    }
}

fn bits(out: &mut Vec<u8>, v: &[bool]) {
    let mut cur = 0u8;
    for (i, &b) in v.iter().enumerate() {
        if b {
            cur |= 0x80 >> (i % 8);
        }
        if i % 8 == 7 {
            out.push(cur);
            cur = 0;
        }
    }
    if !v.len().is_multiple_of(8) {
        out.push(cur);
    }
}

fn write_folder(h: &mut Vec<u8>, f: &FolderSpec) {
    num(h, f.coders.len() as u64);
    for c in &f.coders {
        let complex = c.num_in != 1;
        let mut flags = c.id.len() as u8;
        if complex {
            flags |= 0x10;
        }
        if !c.props.is_empty() {
            flags |= 0x20;
        }
        h.push(flags);
        h.extend_from_slice(&c.id);
        if complex {
            num(h, c.num_in);
            num(h, 1);
        }
        if !c.props.is_empty() {
            num(h, c.props.len() as u64);
            h.extend_from_slice(&c.props);
        }
    }
    for &(i, o) in &f.bind_pairs {
        num(h, i);
        num(h, o);
    }
    if f.packed.len() > 1 {
        for &p in &f.packed {
            num(h, p);
        }
    }
}

/// Streams info (pack + unpack + substreams), pack streams starting at `pack_pos`.
fn streams_info(h: &mut Vec<u8>, folders: &[FolderSpec], pack_pos: u64, folder_crcs: bool) {
    h.push(0x06);
    num(h, pack_pos);
    let packs: Vec<&Vec<u8>> = folders.iter().flat_map(|f| f.pack_streams.iter()).collect();
    num(h, packs.len() as u64);
    h.push(0x09);
    for p in &packs {
        num(h, p.len() as u64);
    }
    h.push(0x00);
    h.push(0x07);
    h.push(0x0B);
    num(h, folders.len() as u64);
    h.push(0x00);
    for f in folders {
        write_folder(h, f);
    }
    h.push(0x0C);
    for f in folders {
        for &s in &f.unpack_sizes {
            num(h, s);
        }
    }
    if folder_crcs {
        h.push(0x0A);
        h.push(0x01);
        for f in folders {
            h.extend_from_slice(&f.substreams[0].1.to_le_bytes());
        }
    }
    h.push(0x00);
    if !folder_crcs {
        h.push(0x08);
        h.push(0x0D);
        for f in folders {
            num(h, f.substreams.len() as u64);
        }
        h.push(0x09);
        for f in folders {
            for s in f
                .substreams
                .iter()
                .take(f.substreams.len().saturating_sub(1))
            {
                num(h, s.0);
            }
        }
        h.push(0x0A);
        h.push(0x01);
        for f in folders {
            for s in &f.substreams {
                h.extend_from_slice(&s.1.to_le_bytes());
            }
        }
        h.push(0x00);
    }
    h.push(0x00);
}

pub struct Builder {
    pub folders: Vec<FolderSpec>,
    pub files: Vec<FileSpec>,
    pub encode_header: bool,
    pub mtime: Option<u64>,
}

impl Builder {
    pub fn new(folders: Vec<FolderSpec>, files: Vec<FileSpec>) -> Self {
        Builder {
            folders,
            files,
            encode_header: false,
            mtime: None,
        }
    }

    pub fn header(&self) -> Vec<u8> {
        let mut h = vec![0x01];
        if !self.folders.is_empty() {
            h.push(0x04);
            streams_info(&mut h, &self.folders, 0, false);
        }
        h.push(0x05);
        let n = self.files.len();
        num(&mut h, n as u64);
        let empty_stream: Vec<bool> = self
            .files
            .iter()
            .map(|f| !matches!(f.kind, Kind::Data))
            .collect();
        if empty_stream.iter().any(|&e| e) {
            let mut p = Vec::new();
            bits(&mut p, &empty_stream);
            h.push(0x0E);
            num(&mut h, p.len() as u64);
            h.extend_from_slice(&p);
            let empties: Vec<bool> = self
                .files
                .iter()
                .filter(|f| !matches!(f.kind, Kind::Data))
                .map(|f| matches!(f.kind, Kind::EmptyFile))
                .collect();
            let mut p = Vec::new();
            bits(&mut p, &empties);
            h.push(0x0F);
            num(&mut h, p.len() as u64);
            h.extend_from_slice(&p);
        }
        let mut names = vec![0u8];
        for f in &self.files {
            for u in f.name.encode_utf16().chain([0]) {
                names.extend_from_slice(&u.to_le_bytes());
            }
        }
        h.push(0x11);
        num(&mut h, names.len() as u64);
        h.extend_from_slice(&names);
        if let Some(t) = self.mtime {
            let mut p = vec![1u8, 0u8];
            for _ in 0..n {
                p.extend_from_slice(&t.to_le_bytes());
            }
            h.push(0x14);
            num(&mut h, p.len() as u64);
            h.extend_from_slice(&p);
        }
        if self.files.iter().any(|f| f.attrib.is_some()) {
            let defined: Vec<bool> = self.files.iter().map(|f| f.attrib.is_some()).collect();
            let mut p = vec![0u8];
            bits(&mut p, &defined);
            p.push(0);
            for f in &self.files {
                if let Some(a) = f.attrib {
                    p.extend_from_slice(&a.to_le_bytes());
                }
            }
            h.push(0x15);
            num(&mut h, p.len() as u64);
            h.extend_from_slice(&p);
        }
        h.push(0x00);
        h.push(0x00);
        h
    }

    pub fn build(&self) -> Vec<u8> {
        let mut data: Vec<u8> = self
            .folders
            .iter()
            .flat_map(|f| f.pack_streams.concat())
            .collect();
        let mut next = self.header();
        if self.encode_header {
            let raw = next;
            let pos = data.len() as u64;
            data.extend_from_slice(&raw);
            let f = FolderSpec::simple(coder(COPY, &[]), raw.clone(), &[&raw]);
            let mut h = vec![0x17];
            streams_info(&mut h, &[f], pos, true);
            next = h;
        }
        let mut out = Vec::new();
        out.extend_from_slice(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C, 0, 4]);
        let mut sh = Vec::new();
        sh.extend_from_slice(&(data.len() as u64).to_le_bytes());
        sh.extend_from_slice(&(next.len() as u64).to_le_bytes());
        sh.extend_from_slice(&crc32(&next).to_le_bytes());
        out.extend_from_slice(&crc32(&sh).to_le_bytes());
        out.extend_from_slice(&sh);
        out.extend_from_slice(&data);
        out.extend_from_slice(&next);
        out
    }
}

/// A fresh empty directory under the system temp dir, removed on drop.
pub struct TempDir(pub PathBuf);

static COUNTER: AtomicU32 = AtomicU32::new(0);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        let p = std::env::temp_dir().join(format!(
            "vmmate-7z-test-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Every path under `root` (relative, sorted), with "/" suffix for directories.
pub fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            let ft = std::fs::symlink_metadata(&p).unwrap().file_type();
            if ft.is_dir() {
                out.push(rel + "/");
                walk(root, &p, out);
            } else if ft.is_symlink() {
                out.push(rel + "@");
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

pub struct Prng(u64);

impl Prng {
    pub fn new(seed: u64) -> Self {
        Prng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// SHA-256 (FIPS 180-4), for verifying cached downloads in tests.
pub fn sha256(data: &mut dyn std::io::Read) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let block = |h: &mut [u32; 8], b: &[u8]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = *h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [
                t1.wrapping_add(t2),
                v[0],
                v[1],
                v[2],
                v[3].wrapping_add(t1),
                v[4],
                v[5],
                v[6],
            ];
        }
        for (a, b) in h.iter_mut().zip(v) {
            *a = a.wrapping_add(b);
        }
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut pending: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    loop {
        let n = data.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        total += n as u64;
        pending.extend_from_slice(&buf[..n]);
        let full = pending.len() / 64 * 64;
        for c in pending[..full].as_chunks::<64>().0 {
            block(&mut h, c);
        }
        pending.drain(..full);
    }
    pending.push(0x80);
    while pending.len() % 64 != 56 {
        pending.push(0);
    }
    pending.extend_from_slice(&(total * 8).to_be_bytes());
    for c in pending.as_chunks::<64>().0 {
        block(&mut h, c);
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}
