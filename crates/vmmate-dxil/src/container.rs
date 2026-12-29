//! The DXIL container: the DXBC chunk format (`DXBC` header, MD5-variant checksum, chunk table)
//! with SM6 parts: `DXIL` (program header + LLVM bitcode), `ILDB` (the same with debug info),
//! `RTS0` (root signature), `ISG1`/`OSG1`/`PSG1` (signatures), `PSV0` (pipeline state
//! validation), `SFI0` (feature flags), `HASH` (shader hash), `STAT` (reflection).
//!
//! Untrusted input: every offset and size is checked; nothing here panics or allocates more than
//! the input's size.

use crate::Error;

const DXIL_MAGIC: u32 = 0x4c49_5844; // "DXIL"

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    let s: [u8; 4] = b.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(s))
}

/// One part of the container.
#[derive(Debug, Clone, Copy)]
pub struct Part<'a> {
    pub tag: [u8; 4],
    pub data: &'a [u8],
}

/// Whether the container's digest was checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Digest {
    /// The digest matches the content (validator-signed, or FXC-style).
    Valid,
    /// All zero: an unsigned container (dxc without a validator, or a tool's output).
    Unsigned,
}

/// The shader kind of a DXIL program header (`DXIL::ShaderKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShaderKind {
    Pixel,
    Vertex,
    Geometry,
    Hull,
    Domain,
    Compute,
    Library,
    RayGeneration,
    Intersection,
    AnyHit,
    ClosestHit,
    Miss,
    Callable,
    Mesh,
    Amplification,
    Node,
}

impl ShaderKind {
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::Pixel,
            1 => Self::Vertex,
            2 => Self::Geometry,
            3 => Self::Hull,
            4 => Self::Domain,
            5 => Self::Compute,
            6 => Self::Library,
            7 => Self::RayGeneration,
            8 => Self::Intersection,
            9 => Self::AnyHit,
            10 => Self::ClosestHit,
            11 => Self::Miss,
            12 => Self::Callable,
            13 => Self::Mesh,
            14 => Self::Amplification,
            15 => Self::Node,
            _ => return None,
        })
    }

    /// The shader-model profile prefix (`vs`, `ps`, `cs`, ...).
    pub fn profile(self) -> &'static str {
        match self {
            Self::Pixel => "ps",
            Self::Vertex => "vs",
            Self::Geometry => "gs",
            Self::Hull => "hs",
            Self::Domain => "ds",
            Self::Compute => "cs",
            Self::Library => "lib",
            Self::Mesh => "ms",
            Self::Amplification => "as",
            Self::RayGeneration
            | Self::Intersection
            | Self::AnyHit
            | Self::ClosestHit
            | Self::Miss
            | Self::Callable => "lib",
            Self::Node => "node",
        }
    }
}

/// The `DXIL` part's headers.
#[derive(Debug, Clone, Copy)]
pub struct Program<'a> {
    pub kind: ShaderKind,
    /// Shader model major.minor from the program version.
    pub major: u32,
    pub minor: u32,
    /// The DXIL version (major << 8 | minor).
    pub dxil_version: u32,
    /// The LLVM bitcode (starts with `BC 0xC0DE`).
    pub bitcode: &'a [u8],
}

/// A parsed container (borrowing the input).
#[derive(Debug, Clone)]
pub struct Container<'a> {
    pub parts: Vec<Part<'a>>,
    pub digest: Digest,
}

impl<'a> Container<'a> {
    /// Parse the chunk table. The digest must match or be all zero (D3D12 rejects any other).
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let bad = |m: &str| Error::Container(m.to_string());
        let (Some(magic), Some(digest), Some(rest)) =
            (bytes.get(0..4), bytes.get(4..20), bytes.get(20..))
        else {
            return Err(bad("shorter than the container header"));
        };
        if bytes.len() < 32 {
            return Err(bad("shorter than the container header"));
        }
        if magic != b"DXBC" {
            return Err(bad("no DXBC magic"));
        }
        let total = u32_at(bytes, 24).ok_or_else(|| bad("header"))? as usize;
        if total != bytes.len() {
            return Err(Error::Container(format!(
                "size field {total} != {} bytes",
                bytes.len()
            )));
        }
        let digest = if digest.iter().all(|b| *b == 0) {
            Digest::Unsigned
        } else if vmmate_dxbc::checksum::dxbc(rest) == digest {
            Digest::Valid
        } else {
            return Err(bad("digest mismatch"));
        };
        let count = u32_at(bytes, 28).ok_or_else(|| bad("header"))? as usize;
        if count > bytes.len().saturating_sub(32) / 4 {
            return Err(bad("part count past the end"));
        }
        let mut parts = Vec::with_capacity(count);
        for i in 0..count {
            let at = i.checked_mul(4).and_then(|x| x.checked_add(32));
            let off = at
                .and_then(|a| u32_at(bytes, a))
                .ok_or_else(|| bad("part offset"))? as usize;
            let size =
                u32_at(bytes, off.saturating_add(4)).ok_or_else(|| bad("part header"))? as usize;
            let start = off.checked_add(8).ok_or_else(|| bad("part header"))?;
            let data = start
                .checked_add(size)
                .and_then(|end| bytes.get(start..end))
                .ok_or_else(|| bad("part past the end"))?;
            let tag: [u8; 4] = bytes
                .get(off..start.saturating_sub(4))
                .and_then(|t| t.try_into().ok())
                .ok_or_else(|| bad("part header"))?;
            parts.push(Part { tag, data });
        }
        Ok(Container { parts, digest })
    }

    pub fn part(&self, tag: &[u8; 4]) -> Option<&'a [u8]> {
        self.parts.iter().find(|c| &c.tag == tag).map(|c| c.data)
    }

    /// The program: `DXIL`, else `ILDB` (debug containers carry only the latter sometimes).
    pub fn program(&self) -> Result<Program<'a>, Error> {
        let data = self
            .part(b"DXIL")
            .or_else(|| self.part(b"ILDB"))
            .ok_or_else(|| Error::Container("no DXIL part".into()))?;
        parse_program(data)
    }

    /// The serialized root signature, if the shader carries one.
    pub fn root_signature(&self) -> Option<&'a [u8]> {
        self.part(b"RTS0")
    }

    /// Shader feature flags (SFI0: a u64 of `D3D_SHADER_REQUIRES_*`).
    pub fn feature_flags(&self) -> u64 {
        match self.part(b"SFI0") {
            Some(d) if d.len() >= 8 => {
                u64::from(u32_at(d, 0).unwrap_or(0)) | (u64::from(u32_at(d, 4).unwrap_or(0)) << 32)
            }
            _ => 0,
        }
    }
}

/// Parse a `DXIL`/`ILDB` part: program header, then the bitcode header and bitcode.
pub fn parse_program(data: &[u8]) -> Result<Program<'_>, Error> {
    let bad = |m: &str| Error::Container(m.to_string());
    let version = u32_at(data, 0).ok_or_else(|| bad("program header"))?;
    let size_dw = u32_at(data, 4).ok_or_else(|| bad("program header"))? as usize;
    if size_dw.saturating_mul(4) > data.len() {
        return Err(bad("program size past the part"));
    }
    let data = data
        .get(..size_dw.saturating_mul(4))
        .ok_or_else(|| bad("program size past the part"))?;
    if u32_at(data, 8) != Some(DXIL_MAGIC) {
        return Err(bad("no DXIL bitcode magic"));
    }
    let dxil_version = u32_at(data, 12).ok_or_else(|| bad("bitcode header"))?;
    let off = u32_at(data, 16).ok_or_else(|| bad("bitcode header"))? as usize;
    let size = u32_at(data, 20).ok_or_else(|| bad("bitcode header"))? as usize;
    let start = 8usize
        .checked_add(off)
        .ok_or_else(|| bad("bitcode offset"))?;
    let bitcode = start
        .checked_add(size)
        .and_then(|end| data.get(start..end))
        .ok_or_else(|| bad("bitcode past the part"))?;
    let kind = ShaderKind::from_u32(version >> 16)
        .ok_or_else(|| Error::Container(format!("shader kind {}", version >> 16)))?;
    Ok(Program {
        kind,
        major: (version >> 4) & 0xf,
        minor: version & 0xf,
        dxil_version,
        bitcode,
    })
}
