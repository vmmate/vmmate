//! DXBC: the container Direct3D 10/11 shader bytecode ships in. This module parses the
//! container (with checksum verification), the input/output signatures and locates the
//! shader program chunk. Pure Rust, no dependencies, platform-independent: it runs in the
//! Windows-side Direct3D DLL and in native tests alike.
//!
//! Layout (little-endian): "DXBC", 16-byte checksum, u32 version (1), u32 total size,
//! u32 chunk count, chunk offsets; each chunk = 4-byte tag, u32 size, payload.

pub mod asm;
pub mod checksum;
pub mod cover;
#[rustfmt::skip]
pub mod opcodes;
pub mod msl;

/// Test corpus access for other crates' tests (tests/dxbc/*/*.dxbc).
pub mod tests_support {
    use std::path::PathBuf;

    pub fn corpus() -> Vec<(PathBuf, Vec<u8>)> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/dxbc");
        let mut out = Vec::new();
        for dir in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            for f in std::fs::read_dir(dir.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                if f.path().extension().is_some_and(|e| e == "dxbc") {
                    out.push((f.path(), std::fs::read(f.path()).unwrap_or_default()));
                }
            }
        }
        out.sort();
        out
    }
}
pub mod program;

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DxbcError {
    TooShort,
    BadMagic,
    BadSize { header: u32, actual: usize },
    BadChunk(usize),
    ChecksumMismatch,
    MissingChunk(&'static str),
    BadSignature(&'static str),
}

impl fmt::Display for DxbcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DxbcError {}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off.checked_add(4)?)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// One chunk: its four-character tag and payload.
#[derive(Debug, Clone, Copy)]
pub struct Chunk<'a> {
    pub tag: [u8; 4],
    pub data: &'a [u8],
}

/// A parsed container (borrowing the bytecode).
#[derive(Debug, Clone)]
pub struct Container<'a> {
    pub chunks: Vec<Chunk<'a>>,
}

impl<'a> Container<'a> {
    /// Parse and verify the checksum (apps cannot load bytecode whose checksum is wrong
    /// on Windows, so a mismatch means corruption or a parser bug).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, DxbcError> {
        if bytes.len() < 32 {
            return Err(DxbcError::TooShort);
        }
        if &bytes[0..4] != b"DXBC" {
            return Err(DxbcError::BadMagic);
        }
        let total = u32_at(bytes, 24).ok_or(DxbcError::TooShort)?;
        if total as usize != bytes.len() {
            return Err(DxbcError::BadSize {
                header: total,
                actual: bytes.len(),
            });
        }
        if checksum::dxbc(&bytes[20..]) != bytes[4..20] {
            return Err(DxbcError::ChecksumMismatch);
        }
        let count = u32_at(bytes, 28).ok_or(DxbcError::TooShort)? as usize;
        let mut chunks = Vec::with_capacity(count.min(bytes.len() / 4));
        for i in 0..count {
            let off = u32_at(bytes, 32 + i * 4).ok_or(DxbcError::BadChunk(i))? as usize;
            let size = u32_at(bytes, off.saturating_add(4)).ok_or(DxbcError::BadChunk(i))? as usize;
            // checked: on 32-bit targets (the i686 D3D DLL) usize is u32, and an offset
            // near 4 GiB would wrap `off + 8` to a small, in-bounds start (release builds
            // do not check overflow) and then panic slicing the tag.
            let start = off.checked_add(8).ok_or(DxbcError::BadChunk(i))?;
            let data = bytes
                .get(start..start.checked_add(size).ok_or(DxbcError::BadChunk(i))?)
                .ok_or(DxbcError::BadChunk(i))?;
            let mut tag = [0u8; 4];
            tag.copy_from_slice(&bytes[off..start - 4]);
            chunks.push(Chunk { tag, data });
        }
        Ok(Container { chunks })
    }

    pub fn chunk(&self, tag: &[u8; 4]) -> Option<&Chunk<'a>> {
        self.chunks.iter().find(|c| &c.tag == tag)
    }

    /// The shader program (SHEX for SM5, SHDR for SM4).
    pub fn program(&self) -> Option<&'a [u8]> {
        self.chunk(b"SHEX")
            .or_else(|| self.chunk(b"SHDR"))
            .map(|c| c.data)
    }

    /// Input signature (ISG1 preferred, else ISGN).
    pub fn input_signature(&self) -> Result<Vec<SigElement>, DxbcError> {
        self.signature(b"ISG1", b"ISGN", "input")
    }

    /// Output signature (OSG1/OSG5 preferred, else OSGN).
    pub fn output_signature(&self) -> Result<Vec<SigElement>, DxbcError> {
        if let Some(c) = self.chunk(b"OSG5") {
            return parse_signature(c.data, SigFormat::V5);
        }
        self.signature(b"OSG1", b"OSGN", "output")
    }

    /// Patch-constant signature of a hull / domain shader (PSG1 preferred, else PCSG).
    pub fn patch_constant_signature(&self) -> Result<Vec<SigElement>, DxbcError> {
        self.signature(b"PSG1", b"PCSG", "patch constant")
    }

    fn signature(
        &self,
        v1: &[u8; 4],
        v0: &[u8; 4],
        what: &'static str,
    ) -> Result<Vec<SigElement>, DxbcError> {
        if let Some(c) = self.chunk(v1) {
            return parse_signature(c.data, SigFormat::V1);
        }
        match self.chunk(v0) {
            Some(c) => parse_signature(c.data, SigFormat::V0),
            None => Err(DxbcError::MissingChunk(what)),
        }
    }
}

/// Program kind and shader-model version from the program's first token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramHeader {
    pub kind: ShaderKind,
    pub major: u32,
    pub minor: u32,
    /// Length of the program in 32-bit tokens.
    pub tokens: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderKind {
    Pixel,
    Vertex,
    Geometry,
    Hull,
    Domain,
    Compute,
    Other(u32),
}

pub fn program_header(program: &[u8]) -> Option<ProgramHeader> {
    let v = u32_at(program, 0)?;
    let tokens = u32_at(program, 4)?;
    let kind = match v >> 16 {
        0 => ShaderKind::Pixel,
        1 => ShaderKind::Vertex,
        2 => ShaderKind::Geometry,
        3 => ShaderKind::Hull,
        4 => ShaderKind::Domain,
        5 => ShaderKind::Compute,
        o => ShaderKind::Other(o),
    };
    Some(ProgramHeader {
        kind,
        major: (v >> 4) & 0xf,
        minor: v & 0xf,
        tokens,
    })
}

/// One element of an input or output signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigElement {
    pub semantic: String,
    pub semantic_index: u32,
    /// D3D_NAME (0 = undefined/user, 1 = SV_Position, 64 = SV_Target, ...).
    pub system_value: u32,
    /// D3D_REGISTER_COMPONENT_TYPE (1 = uint, 2 = sint, 3 = float).
    pub component_type: u32,
    pub register: u32,
    pub mask: u8,
    pub rw_mask: u8,
    pub stream: u32,
    pub min_precision: u32,
}

#[derive(Clone, Copy)]
enum SigFormat {
    V0, // ISGN/OSGN: 24-byte elements
    V1, // ISG1/OSG1: 32-byte elements (stream, min precision)
    V5, // OSG5: 28-byte elements (stream first)
}

/// Bounds on a signature, far above what D3D allows (32 registers of at most 4 elements
/// each; semantic names are identifiers): every element owns a copy of its name and names
/// may be shared, so without them a crafted chunk of N elements all naming one M-byte
/// string would allocate N * M bytes (quadratic in the chunk: gigabytes from a 10 MB blob).
const MAX_SIG_ELEMENTS: usize = 1024;
const MAX_SEMANTIC_NAME: usize = 1024;

fn parse_signature(data: &[u8], fmt: SigFormat) -> Result<Vec<SigElement>, DxbcError> {
    let bad = DxbcError::BadSignature;
    let count = u32_at(data, 0).ok_or(bad("count"))? as usize;
    if count > MAX_SIG_ELEMENTS {
        return Err(bad("count"));
    }
    let (base, size) = (
        8usize,
        match fmt {
            SigFormat::V0 => 24,
            SigFormat::V1 => 32,
            SigFormat::V5 => 28,
        },
    );
    let mut out = Vec::with_capacity(count.min(data.len() / 24));
    for i in 0..count {
        let e = base.saturating_add(i.saturating_mul(size));
        let w = |k: usize| u32_at(data, e.saturating_add(k * 4)).ok_or(bad("element"));
        let (stream, first) = match fmt {
            SigFormat::V0 => (0, 0),
            SigFormat::V1 | SigFormat::V5 => (w(0)?, 1),
        };
        let name_off = w(first)? as usize;
        let mask_word = w(first + 5)?;
        let min_precision = match fmt {
            SigFormat::V1 => w(first + 6)?,
            _ => 0,
        };
        let name_bytes = data.get(name_off..).ok_or(bad("name offset"))?;
        let end = name_bytes
            .iter()
            .take(MAX_SEMANTIC_NAME + 1)
            .position(|b| *b == 0)
            .ok_or(bad("name terminator"))?;
        out.push(SigElement {
            semantic: String::from_utf8_lossy(&name_bytes[..end]).into_owned(),
            semantic_index: w(first + 1)?,
            system_value: w(first + 2)?,
            component_type: w(first + 3)?,
            register: w(first + 4)?,
            mask: (mask_word & 0xff) as u8,
            rw_mask: ((mask_word >> 8) & 0xff) as u8,
            stream,
            min_precision,
        });
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    pub fn corpus() -> Vec<(PathBuf, Vec<u8>)> {
        crate::tests_support::corpus()
    }

    #[test]
    fn rejects_garbage_and_corruption() {
        assert_eq!(Container::parse(b"short").unwrap_err(), DxbcError::TooShort);
        assert_eq!(
            Container::parse(&[0u8; 64]).unwrap_err(),
            DxbcError::BadMagic
        );
        if let Some((_, mut b)) = corpus().into_iter().next() {
            let last = b.len() - 1;
            b[last] ^= 0x55;
            assert_eq!(
                Container::parse(&b).unwrap_err(),
                DxbcError::ChecksumMismatch
            );
        }
    }

    /// An ISGN payload: `count` 24-byte elements that all name the string at `name_off`,
    /// followed by `name`.
    fn isgn(count: u32, elems: usize, name: &[u8]) -> Vec<u8> {
        let name_off = (8 + 24 * elems) as u32;
        let mut b = Vec::new();
        b.extend_from_slice(&count.to_le_bytes());
        b.extend_from_slice(&8u32.to_le_bytes());
        for _ in 0..elems {
            for w in [name_off, 0, 0, 3, 0, 0x0f0f] {
                b.extend_from_slice(&u32::to_le_bytes(w));
            }
        }
        b.extend_from_slice(name);
        b
    }

    #[test]
    fn signature_names_and_counts_are_bounded() {
        // ok: a realistic signature
        let s = parse_signature(&isgn(2, 2, b"TEXCOORD\0"), SigFormat::V0).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[1].semantic, "TEXCOORD");
        // regression: 1200 elements sharing one 64 KiB name made 79 MB of strings from a
        // 94 KB chunk (quadratic: a 10 MB chunk asked for gigabytes)
        let mut long = vec![b'A'; 64 << 10];
        long.push(0);
        assert_eq!(
            parse_signature(&isgn(1200, 1200, &long), SigFormat::V0).unwrap_err(),
            DxbcError::BadSignature("count")
        );
        assert_eq!(
            parse_signature(&isgn(1, 1, &long), SigFormat::V0).unwrap_err(),
            DxbcError::BadSignature("name terminator")
        );
        // the limits themselves are accepted
        let mut name = vec![b'A'; MAX_SEMANTIC_NAME];
        name.push(0);
        let s = parse_signature(&isgn(1024, 1024, &name), SigFormat::V0).unwrap();
        assert_eq!(s.len(), MAX_SIG_ELEMENTS);
        assert_eq!(s[0].semantic.len(), MAX_SEMANTIC_NAME);
    }

    #[test]
    fn every_corpus_shader_parses_with_a_valid_checksum_and_signatures() {
        let corpus = corpus();
        if corpus.is_empty() {
            eprintln!("no DXBC corpus present; skipped");
            return;
        }
        for (path, bytes) in &corpus {
            let c = Container::parse(bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let ins = c
                .input_signature()
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            if name.starts_with("vs-") || name.starts_with("ps-") {
                let prog = c.program().unwrap_or_else(|| panic!("{name}: no program"));
                let h = program_header(prog).unwrap();
                assert_eq!(h.tokens as usize * 4, prog.len(), "{name}: program length");
                let want = if name.starts_with("vs-") {
                    ShaderKind::Vertex
                } else {
                    ShaderKind::Pixel
                };
                assert_eq!(h.kind, want, "{name}");
                assert!(h.major >= 4, "{name}: shader model {}", h.major);
                let outs = c
                    .output_signature()
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
                assert!(!outs.is_empty(), "{name}: no outputs");
                if name.starts_with("ps-") {
                    assert!(
                        outs.iter()
                            .any(|o| o.semantic.eq_ignore_ascii_case("SV_Target")),
                        "{name}"
                    );
                } else {
                    assert!(
                        outs.iter()
                            .any(|o| o.semantic.eq_ignore_ascii_case("SV_Position")),
                        "{name}"
                    );
                }
            }
            for e in &ins {
                assert!(
                    !e.semantic.is_empty() && e.mask != 0 && e.mask <= 0xf,
                    "{name}: {e:?}"
                );
            }
        }
        eprintln!("{} corpus shaders parsed", corpus.len());
    }
}
