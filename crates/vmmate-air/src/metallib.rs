//! The metallib container: a header, a function list of tag groups, a header extension, public
//! and private metadata sections and a bitcode section.
//!
//! Layout sources (facts, no code): the MetalLibraryArchive README (MIT, YuAo) for the header,
//! function list, tag groups and type codes, and DXMT v0.80's metallib writer (MIT, (c) 2023
//! Feifan He; read as a reference, on 18 Nov 2026) for the tag order
//! and the default header and version values a loader has accepted. A tag group starts with its
//! own byte size, the four-byte size field included.

use sha2::{Digest, Sha256};

pub const MAGIC: [u8; 4] = *b"MTLB";
pub const HEADER_LEN: usize = 88;

/// Function type codes of the TYPE tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionType {
    Vertex,
    Fragment,
    Kernel,
    Unqualified,
    Visible,
    Extern,
    Intersection,
    Mesh,
    Object,
    Other(u8),
}

impl FunctionType {
    pub fn code(self) -> u8 {
        match self {
            FunctionType::Vertex => 0,
            FunctionType::Fragment => 1,
            FunctionType::Kernel => 2,
            FunctionType::Unqualified => 3,
            FunctionType::Visible => 4,
            FunctionType::Extern => 5,
            FunctionType::Intersection => 6,
            FunctionType::Mesh => 7,
            FunctionType::Object => 8,
            FunctionType::Other(c) => c,
        }
    }

    pub fn from_code(c: u8) -> Self {
        match c {
            0 => FunctionType::Vertex,
            1 => FunctionType::Fragment,
            2 => FunctionType::Kernel,
            3 => FunctionType::Unqualified,
            4 => FunctionType::Visible,
            5 => FunctionType::Extern,
            6 => FunctionType::Intersection,
            7 => FunctionType::Mesh,
            8 => FunctionType::Object,
            other => FunctionType::Other(other),
        }
    }
}

/// Header fields. The defaults are the values DXMT v0.80 writes (macOS, file version 2.7,
/// executable, target OS macOS 14.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderOptions {
    pub platform: u16,
    pub file_version: (u16, u16),
    pub file_type: u8,
    pub os: u8,
    pub os_version: (u16, u16),
}

impl Default for HeaderOptions {
    fn default() -> Self {
        HeaderOptions {
            platform: 0x8001,
            file_version: (2, 7),
            file_type: 0,
            os: 0x81,
            os_version: (14, 4),
        }
    }
}

/// One function of a library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionEntry {
    pub name: String,
    pub kind: FunctionType,
    /// AIR version (major, minor) of the VERS tag.
    pub air_version: (u16, u16),
    /// Metal language version (major, minor) of the VERS tag.
    pub language_version: (u16, u16),
    /// Index into Library::modules of the bitcode holding this function.
    pub module: usize,
    /// Public metadata tags (VATT, VATY, ...), without the leading size and the closing ENDT.
    pub public_tags: Vec<u8>,
    /// Extra function-list tags written before ENDT (TESS, LAYR), each fourcc, u16 size, bytes.
    pub extra_tags: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Library {
    pub header: HeaderOptions,
    /// Bitcode modules, as written (a Darwin wrapper included).
    pub modules: Vec<Vec<u8>>,
    pub functions: Vec<FunctionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerError(pub String);

impl std::fmt::Display for ContainerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "metallib: {}", self.0)
    }
}

impl std::error::Error for ContainerError {}

fn err<T>(msg: impl Into<String>) -> Result<T, ContainerError> {
    Err(ContainerError(msg.into()))
}

fn tag(out: &mut Vec<u8>, name: &[u8; 4], body: &[u8]) -> Result<(), ContainerError> {
    let Ok(len) = u16::try_from(body.len()) else {
        return err("tag body over 65535 bytes");
    };
    out.extend_from_slice(name);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
    Ok(())
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Encode a library.
pub fn write(lib: &Library) -> Result<Vec<u8>, ContainerError> {
    let mut module_offsets = Vec::with_capacity(lib.modules.len());
    let mut bitcode = Vec::new();
    for m in &lib.modules {
        module_offsets.push(bitcode.len() as u64);
        bitcode.extend_from_slice(m);
    }
    let mut groups = Vec::new();
    let mut public = Vec::new();
    let mut private = Vec::new();
    for f in &lib.functions {
        let (Some(&bc_off), Some(module)) =
            (module_offsets.get(f.module), lib.modules.get(f.module))
        else {
            return err(format!("function {}: no module {}", f.name, f.module));
        };
        if f.name.is_empty() || f.name.as_bytes().contains(&0) {
            return err("function name empty or with a NUL byte");
        }
        let mut g = Vec::new();
        let mut name = f.name.as_bytes().to_vec();
        name.push(0);
        tag(&mut g, b"NAME", &name)?;
        tag(&mut g, b"TYPE", &[f.kind.code()])?;
        tag(&mut g, b"HASH", &sha256(module))?;
        tag(&mut g, b"MDSZ", &(module.len() as u64).to_le_bytes())?;
        let mut offt = Vec::with_capacity(24);
        offt.extend_from_slice(&(public.len() as u64).to_le_bytes());
        offt.extend_from_slice(&(private.len() as u64).to_le_bytes());
        offt.extend_from_slice(&bc_off.to_le_bytes());
        tag(&mut g, b"OFFT", &offt)?;
        let mut vers = Vec::with_capacity(8);
        for v in [
            f.air_version.0,
            f.air_version.1,
            f.language_version.0,
            f.language_version.1,
        ] {
            vers.extend_from_slice(&v.to_le_bytes());
        }
        tag(&mut g, b"VERS", &vers)?;
        g.extend_from_slice(&f.extra_tags);
        g.extend_from_slice(b"ENDT");
        let Ok(size) = u32::try_from(g.len() + 4) else {
            return err("tag group too large");
        };
        groups.extend_from_slice(&size.to_le_bytes());
        groups.extend_from_slice(&g);

        let mut pubmd = f.public_tags.clone();
        pubmd.extend_from_slice(b"ENDT");
        let Ok(pub_size) = u32::try_from(pubmd.len() + 4) else {
            return err("public metadata too large");
        };
        public.extend_from_slice(&pub_size.to_le_bytes());
        public.extend_from_slice(&pubmd);
        private.extend_from_slice(&8u32.to_le_bytes());
        private.extend_from_slice(b"ENDT");
    }
    let Ok(count) = u32::try_from(lib.functions.len()) else {
        return err("too many functions");
    };
    let fl_off = HEADER_LEN as u64;
    let fl_size = groups.len() as u64;
    let ext = b"ENDT";
    let pub_off = fl_off + 4 + fl_size + ext.len() as u64;
    let priv_off = pub_off + public.len() as u64;
    let bc_off = priv_off + private.len() as u64;
    let total = bc_off + bitcode.len() as u64;

    let h = &lib.header;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&h.platform.to_le_bytes());
    out.extend_from_slice(&h.file_version.0.to_le_bytes());
    out.extend_from_slice(&h.file_version.1.to_le_bytes());
    out.push(h.file_type);
    out.push(h.os);
    out.extend_from_slice(&h.os_version.0.to_le_bytes());
    out.extend_from_slice(&h.os_version.1.to_le_bytes());
    for v in [
        total,
        fl_off,
        fl_size,
        pub_off,
        public.len() as u64,
        priv_off,
        private.len() as u64,
        bc_off,
        bitcode.len() as u64,
    ] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    debug_assert_eq!(out.len(), HEADER_LEN);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&groups);
    out.extend_from_slice(ext);
    out.extend_from_slice(&public);
    out.extend_from_slice(&private);
    out.extend_from_slice(&bitcode);
    debug_assert_eq!(out.len() as u64, total);
    Ok(out)
}

/// A function as found by parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFunction {
    pub name: String,
    pub kind: FunctionType,
    pub air_version: Option<(u16, u16)>,
    pub language_version: Option<(u16, u16)>,
    /// Absolute byte range of the function's bitcode in the file.
    pub bitcode: std::ops::Range<usize>,
    /// Absolute byte range of the function's public metadata (after its size field).
    pub public_md: std::ops::Range<usize>,
    pub hash_ok: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLibrary {
    pub header: HeaderOptions,
    pub functions: Vec<ParsedFunction>,
}

struct Rd<'a> {
    d: &'a [u8],
}

impl Rd<'_> {
    fn bytes(&self, at: usize, n: usize) -> Result<&[u8], ContainerError> {
        at.checked_add(n)
            .and_then(|e| self.d.get(at..e))
            .ok_or_else(|| ContainerError(format!("read of {n} bytes at {at} past the end")))
    }
    fn u16(&self, at: usize) -> Result<u16, ContainerError> {
        Ok(u16::from_le_bytes(
            self.bytes(at, 2)?.try_into().unwrap_or([0; 2]),
        ))
    }
    fn u32(&self, at: usize) -> Result<u32, ContainerError> {
        Ok(u32::from_le_bytes(
            self.bytes(at, 4)?.try_into().unwrap_or([0; 4]),
        ))
    }
    fn u64(&self, at: usize) -> Result<u64, ContainerError> {
        Ok(u64::from_le_bytes(
            self.bytes(at, 8)?.try_into().unwrap_or([0; 8]),
        ))
    }
}

fn range(
    off: u64,
    size: u64,
    len: usize,
    what: &str,
) -> Result<std::ops::Range<usize>, ContainerError> {
    let (Ok(o), Ok(s)) = (usize::try_from(off), usize::try_from(size)) else {
        return err(format!("{what} out of range"));
    };
    match o.checked_add(s) {
        Some(e) if e <= len => Ok(o..e),
        _ => err(format!("{what} out of range")),
    }
}

/// Walk and check a metallib: header, section bounds, every tag group, every function's
/// metadata and bitcode range and its SHA-256. Never panics on any input (fuzzed).
pub fn parse(data: &[u8]) -> Result<ParsedLibrary, ContainerError> {
    let r = Rd { d: data };
    if r.bytes(0, 4)? != MAGIC {
        return err("no MTLB magic");
    }
    if data.len() < HEADER_LEN {
        return err("short header");
    }
    let header = HeaderOptions {
        platform: r.u16(4)?,
        file_version: (r.u16(6)?, r.u16(8)?),
        file_type: r.bytes(10, 1)?[0],
        os: r.bytes(11, 1)?[0],
        os_version: (r.u16(12)?, r.u16(14)?),
    };
    if r.u64(16)? != data.len() as u64 {
        return err("file size field differs from the data length");
    }
    let fl = range(r.u64(24)?, r.u64(32)?, data.len(), "function list")?;
    let public = range(r.u64(40)?, r.u64(48)?, data.len(), "public metadata")?;
    let private = range(r.u64(56)?, r.u64(64)?, data.len(), "private metadata")?;
    let bitcode = range(r.u64(72)?, r.u64(80)?, data.len(), "bitcode")?;
    if fl.start < HEADER_LEN {
        return err("function list overlaps the header");
    }
    let count = r.u32(fl.start)? as usize;
    let groups_end = fl
        .end
        .checked_add(4)
        .ok_or_else(|| ContainerError("function list end".into()))?;
    if groups_end > data.len() {
        return err("function list past the end");
    }
    // each tag group needs at least its size and an ENDT
    if count > (fl.end - fl.start) / 8 {
        return err("function count larger than the list can hold");
    }
    let mut functions = Vec::with_capacity(count.min(data.len() / 16));
    let mut at = fl.start + 4;
    // Functions usually share one module: hash each range once, and stop checking hashes (hash_ok
    // None) past a budget proportional to the file, so a hostile list cannot force quadratic work.
    let mut digests: std::collections::HashMap<(usize, usize), [u8; 32]> = Default::default();
    let mut hash_budget = data.len().saturating_mul(4).max(1 << 20);
    for i in 0..count {
        let size = r.u32(at)? as usize;
        let end = at
            .checked_add(size)
            .filter(|&e| e <= groups_end && size >= 8);
        let Some(end) = end else {
            return err(format!("function {i}: tag group size {size} out of range"));
        };
        let mut p = at + 4;
        let (mut name, mut kind, mut hash, mut mdsz, mut offt, mut vers) =
            (None, None, None, None, None, None);
        loop {
            let t = r.bytes(p, 4)?;
            if t == b"ENDT" {
                p += 4;
                break;
            }
            let len = r.u16(p + 4)? as usize;
            let body = r.bytes(p + 6, len)?;
            if p + 6 + len > end {
                return err(format!("function {i}: tag past its group"));
            }
            match t {
                b"NAME" => {
                    let Some((&0, s)) = body.split_last() else {
                        return err(format!("function {i}: NAME not NUL-terminated"));
                    };
                    let Ok(s) = std::str::from_utf8(s) else {
                        return err(format!("function {i}: NAME not UTF-8"));
                    };
                    name = Some(s.to_string());
                }
                b"TYPE" if len == 1 => kind = Some(FunctionType::from_code(body[0])),
                b"HASH" if len == 32 => hash = Some(body.to_vec()),
                b"MDSZ" if len == 8 => mdsz = Some(Rd { d: body }.u64(0)?),
                b"OFFT" if len == 24 => {
                    let b = Rd { d: body };
                    offt = Some((b.u64(0)?, b.u64(8)?, b.u64(16)?));
                }
                b"VERS" if len == 8 => {
                    let b = Rd { d: body };
                    vers = Some(((b.u16(0)?, b.u16(2)?), (b.u16(4)?, b.u16(6)?)));
                }
                b"TYPE" | b"HASH" | b"MDSZ" | b"OFFT" | b"VERS" => {
                    return err(format!(
                        "function {i}: tag {} has a bad size",
                        String::from_utf8_lossy(t)
                    ));
                }
                _ => {}
            }
            p += 6 + len;
        }
        if p != end {
            return err(format!("function {i}: ENDT before the end of its group"));
        }
        let (Some(name), Some(kind), Some(mdsz), Some((pub_o, _priv_o, bc_o))) =
            (name, kind, mdsz, offt)
        else {
            return err(format!("function {i}: NAME, TYPE, MDSZ or OFFT missing"));
        };
        let bc = range(bc_o, mdsz, bitcode.len(), "function bitcode")?;
        let bc = bitcode.start + bc.start..bitcode.start + bc.end;
        let pub_start = usize::try_from(pub_o)
            .ok()
            .and_then(|o| public.start.checked_add(o));
        let Some(pub_start) =
            pub_start.filter(|&s| s.checked_add(4).is_some_and(|e| e <= public.end))
        else {
            return err(format!("function {i}: public metadata offset out of range"));
        };
        let pub_end = usize::try_from(r.u32(pub_start)?)
            .ok()
            .filter(|&len| len >= 4)
            .and_then(|len| pub_start.checked_add(len));
        let Some(pub_end) = pub_end.filter(|&e| e <= public.end) else {
            return err(format!("function {i}: public metadata past its section"));
        };
        let body = &data[bc.clone()];
        let magic_ok =
            body.starts_with(b"BC\xc0\xde") || body.starts_with(&0x0b17_c0de_u32.to_le_bytes());
        if !magic_ok {
            return err(format!("function {i}: bitcode has no magic"));
        }
        let digest = match digests.get(&(bc.start, bc.end)) {
            Some(d) => Some(*d),
            None if body.len() <= hash_budget => {
                hash_budget -= body.len();
                let d = sha256(body);
                digests.insert((bc.start, bc.end), d);
                Some(d)
            }
            None => None,
        };
        // Recorded, not fatal: in a library whose functions share one module, a function's
        // HASH need not be the module's SHA-256. In a library with one function per module
        // it matches.
        let hash_ok = hash.zip(digest).map(|(h, d)| h == d);
        functions.push(ParsedFunction {
            name,
            kind,
            air_version: vers.map(|v| v.0),
            language_version: vers.map(|v| v.1),
            bitcode: bc,
            public_md: pub_start + 4..pub_end,
            hash_ok,
        });
        at = end;
    }
    if at != fl.end + 4 {
        return err("function list size differs from its tag groups");
    }
    let _ = private;
    Ok(ParsedLibrary { header, functions })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> Library {
        let bc = crate::bitcode::darwin_wrap(b"BC\xc0\xde\x01\x02\x03\x04");
        Library {
            header: HeaderOptions::default(),
            modules: vec![bc],
            functions: vec![FunctionEntry {
                name: "k".into(),
                kind: FunctionType::Kernel,
                air_version: (2, 6),
                language_version: (3, 1),
                module: 0,
                public_tags: Vec::new(),
                extra_tags: Vec::new(),
            }],
        }
    }

    #[test]
    fn single_function_layout_matches_the_reference_shape() {
        let out = write(&lib()).unwrap();
        assert_eq!(&out[0..4], b"MTLB");
        let r = Rd { d: &out };
        assert_eq!(r.u64(16).unwrap(), out.len() as u64);
        assert_eq!(r.u64(24).unwrap(), 88);
        let fl_size = r.u64(32).unwrap();
        // count, then the group whose size equals the list size, then the ENDT extension
        assert_eq!(r.u32(88).unwrap(), 1);
        assert_eq!(u64::from(r.u32(92).unwrap()), fl_size);
        assert_eq!(r.u64(40).unwrap(), 88 + 4 + fl_size + 4);
        assert_eq!(&out[(88 + 4 + fl_size) as usize..][..4], b"ENDT");
        let p = parse(&out).unwrap();
        assert_eq!(p.functions.len(), 1);
        assert_eq!(p.functions[0].name, "k");
        assert_eq!(p.functions[0].kind, FunctionType::Kernel);
        assert_eq!(p.functions[0].hash_ok, Some(true));
        assert_eq!(p.functions[0].air_version, Some((2, 6)));
        assert_eq!(&out[p.functions[0].public_md.clone()], b"ENDT");
    }

    #[test]
    fn several_functions_share_or_split_modules() {
        let mut l = lib();
        l.modules
            .push(crate::bitcode::darwin_wrap(b"BC\xc0\xde\x09\x09\x09\x09"));
        let mut f2 = l.functions[0].clone();
        f2.name = "k2".into();
        f2.module = 1;
        let mut f3 = l.functions[0].clone();
        f3.name = "k3".into();
        l.functions.push(f2);
        l.functions.push(f3);
        let out = write(&l).unwrap();
        let p = parse(&out).unwrap();
        let names: Vec<_> = p.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["k", "k2", "k3"]);
        assert_eq!(
            &out[p.functions[1].bitcode.clone()],
            l.modules[1].as_slice()
        );
        assert_eq!(p.functions[0].bitcode, p.functions[2].bitcode);
    }

    #[test]
    fn corruption_is_reported() {
        let out = write(&lib()).unwrap();
        let mut bad = out.clone();
        let last = bad.len() - 20;
        bad[last] ^= 1;
        assert_eq!(parse(&bad).unwrap().functions[0].hash_ok, Some(false));
        assert!(parse(&out[..out.len() - 1]).is_err());
        let mut big = out.clone();
        big[88] = 0xff;
        assert!(parse(&big).is_err());
        assert!(
            write(&Library {
                modules: vec![],
                ..lib()
            })
            .is_err()
        );
    }
}
