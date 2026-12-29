//! Installer intel (docs/designs/installer-intel.md): how to install a file silently and which
//! redistributables a program needs, from its bytes alone. Static and bounded like [`crate::inspect`]:
//! nothing is run, extracted or decompressed; every table, count and string is capped; malformed input
//! gives less information, never a panic.
//!
//! The controller calls [`crate::installer_intel_file`] only when [`enabled`] (`VMMATE_INSTALLER_INTEL=1`,
//! default off).

use serde::Serialize;
use std::cell::Cell;
use vmmate_pe::Pe;
use vmmate_pe::image::dir;
use vmmate_pe::imports::{DelayImports, Imports};

use crate::msi;

/// Positioned reads of the file being looked at (a byte slice, or an open file on unix).
pub(crate) trait At {
    fn size(&self) -> u64;
    /// Fill `buf` from `off`; false when it is not all there.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> bool;
}

impl At for &[u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> bool {
        let Ok(off) = usize::try_from(off) else {
            return false;
        };
        match off
            .checked_add(buf.len())
            .and_then(|end| self.get(off..end))
        {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    }
}

/// `At` with a cap on the bytes read in total.
pub(crate) struct Budget<'a> {
    at: &'a dyn At,
    left: Cell<u64>,
}

impl<'a> Budget<'a> {
    pub(crate) fn new(at: &'a dyn At, max: u64) -> Self {
        Budget {
            at,
            left: Cell::new(max),
        }
    }
    pub(crate) fn size(&self) -> u64 {
        self.at.size()
    }
    pub(crate) fn read(&self, off: u64, n: usize) -> Option<Vec<u8>> {
        let mut v = vec![0u8; n];
        self.fill(off, &mut v).then_some(v)
    }
    /// Fill `buf` from `off` (false when it is not all there or passes the cap).
    pub(crate) fn fill(&self, off: u64, buf: &mut [u8]) -> bool {
        let left = self.left.get();
        if buf.len() as u64 > left {
            self.left.set(0);
            return false;
        }
        self.left.set(left - buf.len() as u64);
        self.at.read_at(off, buf)
    }
}

/// The switch the controller checks before it uses this (default off).
pub const SWITCH: &str = "VMMATE_INSTALLER_INTEL";

/// `VMMATE_INSTALLER_INTEL=1`.
pub fn enabled() -> bool {
    std::env::var_os(SWITCH).is_some_and(|v| v == "1")
}

/// Contiguous bytes from the start looked at (as [`crate::inspect::SCAN_MAX`]).
const HEAD: usize = 16 << 20;
/// Bytes read beyond the head (the InstallShield file table, an MSI's streams).
const POS_MAX: u64 = 8 << 20;
/// Names kept in `bundled` and DLLs per need.
const MAX_NAMES: usize = 32;
/// Imported DLLs looked at (static + delay).
const MAX_DLLS: usize = 512;
/// Files of one cabinet's table, cabinets per file, InstallShield stream entries.
const MAX_CAB_FILES: usize = 4096;
const MAX_CABS: usize = 8;
const MAX_IS_FILES: usize = 4096;
/// Bytes of a cabinet read for its header and file table.
const CAB_TABLE_MAX: usize = 256 << 10;
/// Longest text kept.
const MAX_TEXT: usize = 128;

/// One command of a silent install. `program` is `{file}` (the installer itself), `msiexec`, or a
/// path under `{dir}` (a fresh temporary directory the controller makes); `{file}` and `{dir}` in
/// `args` are replaced the same way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Step {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Installer {
    /// nsis, inno, installshield, wix-burn, msi, iexpress, ms-chainer (Visual Studio 2010-style
    /// setup: VC++ 2010), ms-box (.NET 4.5+ offline installers), ms-sfx (VC++ 2008), 7zip-install,
    /// 7z-sfx, oalinst.
    pub kind: &'static str,
    /// The authoring tool's version: NSIS `3.08`, Inno `6.3.0`, InstallShield `24.0.573`, an MSI's
    /// creating application (`WiX Toolset (4.0.4.0)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// installshield: msi, installscript or installscript-msi; nsis: uninstaller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flavor: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    /// An MSI's platform (`x86`, `x64`, `arm64`, from its `Template`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// The silent install; empty when this kind has no generic one (see `note`). Each argv element
    /// is passed as one argument; `{dir}` must be a path without spaces (IExpress `/T:{dir}`).
    pub silent: Vec<Step>,
    /// The contract with the controller: run `silent` unattended only when `sure` (the kind's
    /// documented unattended mode, checked against the file's own structure). When false, the
    /// steps are a best guess at most: run the installer interactively instead.
    pub sure: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
    /// The program a self-extractor runs (7z SFX `RunProgram`, IExpress `RUNPROGRAM`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs: Option<String>,
}

/// A redistributable a program needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Need {
    /// `vcredist-x64` (2015-2022, the controller's fetch ids), `vcredist2010-x86`, `vc-debug-runtime`,
    /// `dotnetfx`, `dotnet-runtime`, `dotnet-desktop-runtime`, `directx-jun2010`, `xna40`, `xna31`,
    /// `physx-legacy`, `openal`.
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The imports (or metadata) that show it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub from: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Intel {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installer: Option<Installer>,
    /// For a program (not an installer): what it needs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<Need>,
    /// Redistributables an installer carries in a directory readable without decompressing
    /// (cabinet file tables, InstallShield's stream table).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bundled: Vec<String>,
}

fn step(program: &str, args: &[&str]) -> Step {
    Step {
        program: program.into(),
        args: args.iter().map(|a| (*a).into()).collect(),
    }
}

fn clean(s: &str) -> Option<String> {
    let t: String = s
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' | '\u{00ad}')
        })
        .take(MAX_TEXT)
        .collect();
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0;
    while let Some(p) = hay[i..=hay.len() - needle.len()]
        .iter()
        .position(|&b| b == first)
    {
        let at = i + p;
        if hay[at..].starts_with(needle) {
            return Some(at);
        }
        i = at + 1;
        if i > hay.len() - needle.len() {
            break;
        }
    }
    None
}

fn u16le(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(o..o.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32le(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(o..o.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// Keep `s` (made safe to show) once.
fn push_name(v: &mut Vec<String>, s: &str) {
    let Some(s) = clean(s) else { return };
    if v.len() < MAX_NAMES && !v.iter().any(|x| x.eq_ignore_ascii_case(&s)) {
        v.push(s);
    }
}

/// A file name of a redistributable an installer may carry.
fn redist_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let base = n.rsplit(['/', '\\']).next().unwrap_or(&n);
    [
        "vcredist",
        "vc_redist",
        "vcrun",
        "dotnetfx",
        "ndp4",
        "ndp3",
        "netfx",
        "windowsdesktop-runtime",
        "dotnet-runtime",
        "dxsetup",
        "directx",
        "dxwebsetup",
        "oalinst",
        "physx",
        "xnafx",
        "msxml",
        "aceredist",
        "sqlncli",
        "webview2",
        "microsoftedgewebview2",
        "vc_red",
    ]
    .iter()
    .any(|p| base.contains(p))
}

/// File names in a cabinet's CFFILE table (uncompressed; `b` starts at `MSCF`).
fn cab_names(b: &[u8]) -> Option<Vec<String>> {
    if !b.starts_with(b"MSCF") || u32le(b, 4)? != 0 || u16le(b, 24)? != 0x0103 {
        return None;
    }
    let size = u32le(b, 8)? as usize;
    let mut o = u32le(b, 16)? as usize;
    let n = usize::from(u16le(b, 28)?).min(MAX_CAB_FILES);
    if size < 36 || o >= size || n == 0 {
        return None;
    }
    let mut out = Vec::new();
    for _ in 0..n {
        let name = b.get(o.checked_add(16)?..)?;
        let len = name.iter().take(256).position(|&c| c == 0)?;
        out.push(String::from_utf8_lossy(&name[..len]).into_owned());
        o = o.checked_add(16 + len + 1)?;
    }
    Some(out)
}

/// The cabinets that start inside `b` (scanned for a valid header), at most [`MAX_CABS`].
fn cabs_in(b: &[u8]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut i = 0;
    while out.len() < MAX_CABS {
        let Some(p) = find(&b[i..], b"MSCF\0\0\0\0") else {
            break;
        };
        if let Some(names) = cab_names(&b[i + p..]) {
            out.push(names);
        }
        i += p + 4;
    }
    out
}

/// The RVA and size of the `RT_RCDATA` resource named `want` (first language).
fn rcdata_loc(pe: &Pe, want: &str) -> Option<(u32, usize)> {
    let base = pe.dir(dir::RESOURCE)?.rva;
    let rd16 = |o: u32| pe.u16_at(base.checked_add(o)?, "resource").ok();
    let rd32 = |o: u32| pe.u32_at(base.checked_add(o)?, "resource").ok();
    let entries = |o: u32| -> Option<Vec<(u32, u32)>> {
        let n = (usize::from(rd16(o.checked_add(12)?)?) + usize::from(rd16(o.checked_add(14)?)?))
            .min(4096);
        (0..n)
            .map(|i| {
                let e = o.checked_add(16 + 8 * i as u32)?;
                Some((rd32(e)?, rd32(e.checked_add(4)?)?))
            })
            .collect()
    };
    let (_, ty) = entries(0)?
        .into_iter()
        .find(|&(n, t)| n == 10 && t & 0x8000_0000 != 0)?;
    let want16: Vec<u16> = want.encode_utf16().collect();
    let (_, name) = entries(ty & 0x7fff_ffff)?.into_iter().find(|&(n, _)| {
        if n & 0x8000_0000 == 0 {
            return false;
        }
        let o = n & 0x7fff_ffff;
        let Some(len) = rd16(o) else { return false };
        usize::from(len) == want16.len()
            && want16.iter().enumerate().all(|(i, &c)| {
                o.checked_add(2 + 2 * i as u32)
                    .and_then(rd16)
                    .is_some_and(|x| {
                        (if (0x61..=0x7a).contains(&x) {
                            x - 0x20
                        } else {
                            x
                        }) == c
                    })
            })
    })?;
    let mut t = name;
    for _ in 0..2 {
        if t & 0x8000_0000 == 0 {
            break;
        }
        t = entries(t & 0x7fff_ffff)?.first()?.1;
    }
    if t & 0x8000_0000 != 0 {
        return None;
    }
    Some((rd32(t)?, rd32(t.checked_add(4)?)? as usize))
}

/// At most `cap` bytes of `rva..rva+size`: from the head when they are there, else by position
/// through the section's raw data (a resource past the 16 MiB head, or past the section's
/// virtual size, as installers' payload resources are).
fn rva_bytes(pe: &Pe, b: &Budget, rva: u32, size: usize, cap: usize) -> Option<Vec<u8>> {
    let n = size.min(cap);
    if let Ok(v) = pe.bytes_at(rva, n, "resource data") {
        return Some(v.to_vec());
    }
    let s = pe.sections().iter().find(|s| {
        rva >= s.virtual_address && u64::from(rva - s.virtual_address) < u64::from(s.raw_size)
    })?;
    let off = u64::from(s.raw_ptr) + u64::from(rva - s.virtual_address);
    let n = n.min((u64::from(s.raw_ptr) + u64::from(s.raw_size)).saturating_sub(off) as usize);
    b.read(off, n)
}

/// The data of the `RT_RCDATA` resource named `want`, at most `cap` bytes.
fn rcdata(pe: &Pe, b: &Budget, want: &str, cap: usize) -> Option<Vec<u8>> {
    let (rva, size) = rcdata_loc(pe, want)?;
    rva_bytes(pe, b, rva, size, cap)
}

fn ascii_text(b: &[u8]) -> Option<String> {
    let b = b.split(|&c| c == 0).next()?;
    clean(&String::from_utf8_lossy(b))
}

/// The version after `marker` (digits, letters and dots, as `3.08`, `6.3.0`, `3.0b1`).
fn version_after(head: &[u8], marker: &[u8]) -> Option<String> {
    let p = find(head, marker)? + marker.len();
    let v: String = head[p..]
        .iter()
        .take(24)
        .take_while(|c| c.is_ascii_alphanumeric() || **c == b'.')
        .map(|&c| char::from(c))
        .collect();
    (!v.is_empty()).then_some(v)
}

/// The NSIS first header at a 512-byte boundary from `overlay`: its flags.
fn nsis_flags(head: &[u8], overlay: usize) -> Option<u32> {
    let mut o = overlay.next_multiple_of(512);
    while o + 28 <= head.len() && o < overlay.saturating_add(HEAD) {
        if head[o + 4..o + 20] == *b"\xef\xbe\xad\xdeNullsoftInst" {
            let flags = u32le(head, o)?;
            return (flags & !0xf == 0).then_some(flags);
        }
        o += 512;
    }
    None
}

const IS_STREAM: &[u8] = b"ISSetupStream\0";

/// The file names of an InstallShield `ISSetupStream` (type 3 table; the data between entries is
/// skipped with positioned reads, never read).
fn is_stream_names(b: &Budget, overlay: u64) -> Vec<String> {
    let mut out = Vec::new();
    let Some(h) = b.read(overlay, 46) else {
        return out;
    };
    if !h.starts_with(IS_STREAM) || u32le(&h, 16) != Some(3) {
        return out;
    }
    let n = usize::from(u16le(&h, 14).unwrap_or(0)).min(MAX_IS_FILES);
    let mut o = overlay + 46;
    for _ in 0..n {
        let Some(a) = b.read(o, 24) else { break };
        let (Some(name_len), Some(size)) = (u32le(&a, 0), u32le(&a, 10)) else {
            break;
        };
        if name_len == 0 || name_len > 1024 || name_len % 2 != 0 {
            break;
        }
        let Some(nb) = b.read(o + 24, name_len as usize) else {
            break;
        };
        let units: Vec<u16> = nb
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        out.push(String::from_utf16_lossy(&units));
        o += 24 + u64::from(name_len) + u64::from(size);
        if o >= b.size() {
            break;
        }
    }
    out
}

/// `{GUID}.Name.msi` (an InstallShield prerequisite) -> `Name.msi`.
fn strip_guid(n: &str) -> &str {
    if n.starts_with('{')
        && let Some(p) = n.find("}.")
    {
        return &n[p + 2..];
    }
    n
}

fn installshield(
    pe: &Pe,
    head: &[u8],
    b: &Budget,
    overlay: usize,
) -> Option<(Installer, Vec<String>)> {
    let version =
        vmmate_pe::resource::version_string(pe, "ISInternalVersion").and_then(|s| clean(&s));
    let at_overlay = head
        .get(overlay..)
        .is_some_and(|o| o.starts_with(IS_STREAM) || o.starts_with(b"InstallShield"));
    if version.is_none() && !at_overlay {
        return None;
    }
    let names = is_stream_names(b, overlay as u64);
    let lower: Vec<String> = names.iter().map(|n| n.to_ascii_lowercase()).collect();
    let script = lower.iter().any(|n| {
        matches!(
            n.as_str(),
            "setup.inx" | "data1.hdr" | "data1.cab" | "setup.ins"
        )
    });
    let isscript = lower.iter().any(|n| strip_guid(n).starts_with("isscript"));
    let main_msi = lower
        .iter()
        .any(|n| n.ends_with(".msi") && !n.starts_with('{') && !n.starts_with("isscript"));
    let flavor = match (main_msi, script || isscript) {
        (true, true) => Some("installscript-msi"),
        (true, false) => Some("msi"),
        (false, true) => Some("installscript"),
        (false, false) => None,
    };
    let mut bundled = Vec::new();
    for n in &names {
        let s = strip_guid(n);
        if n.starts_with('{') || redist_name(s) {
            push_name(&mut bundled, s);
        }
    }
    let msi_args = step("{file}", &["/s", "/v/qn"]);
    let (silent, sure, note) = match flavor {
        Some("msi") => (vec![msi_args], true, None),
        Some("installscript") => (
            Vec::new(),
            false,
            Some(
                "InstallScript: a silent install needs a response file recorded with /r (setup.iss)",
            ),
        ),
        Some(_) => (
            vec![msi_args],
            false,
            Some(
                "InstallScript MSI: /s /v/qn skips the MSI UI; its script dialogs may still need a setup.iss",
            ),
        ),
        None => (
            vec![msi_args],
            false,
            Some("InstallShield launcher without a readable file table"),
        ),
    };
    Some((
        Installer {
            kind: "installshield",
            version,
            flavor,
            silent,
            sure,
            note,
            ..Installer::default()
        },
        bundled,
    ))
}

/// The value of `key="..."` in a 7z SFX config.
fn sfx_value(cfg: &str, key: &str) -> Option<String> {
    cfg.lines().find_map(|l| {
        let l = l.trim();
        let rest = l.strip_prefix(key)?.trim_start().strip_prefix('=')?.trim();
        clean(rest.trim_matches('"'))
    })
}

fn arch(machine: u16) -> Option<&'static str> {
    match machine {
        0x14c => Some("x86"),
        0x8664 => Some("x64"),
        0xaa64 | 0xa641 | 0xa64e => Some("arm64"),
        _ => None,
    }
}

/// A VC++ runtime DLL (lower case, no `.dll`): (year, debug build).
fn vc_runtime(d: &str) -> Option<(u32, bool)> {
    for p in [
        "msvcr",
        "msvcp",
        "vcruntime",
        "concrt",
        "vccorlib",
        "vcomp",
        "vcamp",
        "mfcm",
        "mfc",
        "atl",
    ] {
        let Some(rest) = d.strip_prefix(p) else {
            continue;
        };
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            continue;
        }
        let tail = &rest[digits.len()..];
        let year = match digits.as_str() {
            "80" => 2005,
            "90" => 2008,
            "100" => 2010,
            "110" => 2012,
            "120" => 2013,
            "140" => 2015,
            _ => return None,
        };
        return Some((year, tail.starts_with('d') || tail.ends_with('d')));
    }
    None
}

/// The redistributable that installs DLL `dll` (any case, with or without `.dll`): `directx-jun2010`
/// (the DirectX end-user runtime's D3DX, D3DCompiler 33-43, XInput 1.1-1.3, XAudio2, X3DAudio, XAPOFX
/// and XACT DLLs), `physx-legacy` (the PhysX 2.x loader, core and cooking DLLs) or `openal`
/// (`OpenAL32.dll`). None for every other DLL, including those Windows itself ships (`d3dcompiler_47`).
pub fn redist_for_dll(dll: &str) -> Option<&'static str> {
    let d = dll.to_ascii_lowercase();
    let d = d.strip_suffix(".dll").unwrap_or(&d);
    if directx_redist(d) {
        Some("directx-jun2010")
    } else if matches!(
        d,
        "physxloader"
            | "physxloader64"
            | "physxcore"
            | "physxcore64"
            | "physxcooking"
            | "physxcooking64"
    ) {
        Some("physx-legacy")
    } else if d == "openal32" {
        Some("openal")
    } else {
        None
    }
}

/// A DLL of the DirectX end-user runtime (June 2010), not part of Windows.
fn directx_redist(d: &str) -> bool {
    const RANGES: &[(&str, u32, u32)] = &[
        ("d3dx9_", 24, 43),
        ("d3dx10_", 33, 43),
        ("d3dx11_", 42, 43),
        ("d3dcompiler_", 33, 43),
        ("d3dcsx_", 42, 43),
        ("xinput1_", 1, 3),
        ("xaudio2_", 0, 7),
        ("x3daudio1_", 0, 7),
        ("xapofx1_", 0, 5),
        ("xactengine2_", 0, 10),
        ("xactengine3_", 0, 7),
    ];
    d == "d3dx10"
        || RANGES.iter().any(|&(p, lo, hi)| {
            d.strip_prefix(p)
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|n| (lo..=hi).contains(&n))
        })
}

fn add_need(needs: &mut Vec<Need>, id: String, version: Option<String>, from: &str) {
    let version = version.as_deref().and_then(clean);
    if let Some(n) = needs.iter_mut().find(|n| n.id == id) {
        push_name(&mut n.from, from);
        return;
    }
    if needs.len() < MAX_NAMES {
        let mut n = Need {
            id,
            version,
            from: Vec::new(),
        };
        push_name(&mut n.from, from);
        needs.push(n);
    }
}

/// The version after `marker` in .NET metadata or JSON (`4.8`, `8.0`).
fn dotted_after(b: &[u8], marker: &[u8]) -> Option<String> {
    let p = find(b, marker)? + marker.len();
    let v: String = b[p..]
        .iter()
        .take(16)
        .take_while(|c| c.is_ascii_digit() || **c == b'.')
        .map(|&c| char::from(c))
        .collect();
    let v = v.trim_end_matches('.').to_string();
    (!v.is_empty()).then_some(v)
}

/// The .NET needs of a managed image: CLR version from the metadata root, the target framework
/// from its `TargetFrameworkAttribute` blob, XNA from its assembly references.
fn clr_needs(pe: &Pe, needs: &mut Vec<Need>) {
    let Some(cor) = pe.dir(dir::COM_DESCRIPTOR).filter(|d| d.rva != 0) else {
        return;
    };
    let Ok(h) = pe.bytes_at(cor.rva, 24, "cor20") else {
        return;
    };
    let (Some(md_rva), Some(md_size)) = (u32le(h, 8), u32le(h, 12)) else {
        return;
    };
    let Ok(md) = pe.bytes_at(md_rva, (md_size as usize).min(HEAD), "metadata") else {
        return;
    };
    let runtime = (u32le(md, 0) == Some(0x424a_5342))
        .then(|| {
            let len = (u32le(md, 12)? as usize).min(255);
            ascii_text(md.get(16..16 + len)?)
        })
        .flatten();
    let core = dotted_after(md, b".NETCoreApp,Version=v");
    let desktop =
        find(md, b"System.Windows.Forms").is_some() || find(md, b"PresentationFramework").is_some();
    if let Some(v) = core {
        let id = if desktop {
            "dotnet-desktop-runtime"
        } else {
            "dotnet-runtime"
        };
        add_need(needs, id.into(), Some(v), "TargetFramework .NETCoreApp");
    } else if let Some(v) = dotted_after(md, b".NETFramework,Version=v") {
        add_need(
            needs,
            "dotnetfx".into(),
            Some(v),
            "TargetFramework .NETFramework",
        );
    } else if let Some(r) = runtime.as_deref() {
        let v = match r.get(..4) {
            Some("v4.0") => Some("4.0"),
            Some("v2.0") => Some("3.5"),
            Some("v1.1") => Some("1.1"),
            Some("v1.0") => Some("1.0"),
            _ => None,
        };
        if let Some(v) = v {
            add_need(needs, "dotnetfx".into(), Some(v.into()), r);
        }
    }
    if find(md, b"Microsoft.Xna.Framework").is_some() {
        let id = if runtime.as_deref().is_some_and(|r| r.starts_with("v4")) {
            "xna40"
        } else {
            "xna31"
        };
        add_need(needs, id.into(), None, "Microsoft.Xna.Framework");
    }
}

/// A .NET (Core) application host: the runtime its embedded or bundled runtimeconfig names.
fn apphost_needs(head: &[u8], needs: &mut Vec<Need>) {
    if find(head, b"DOTNET_ROOT").is_none() || find(head, b"hostfxr").is_none() {
        return;
    }
    if find(head, b"\"includedFrameworks\"").is_some() {
        return;
    }
    let desktop = find(head, b"\"Microsoft.WindowsDesktop.App\"").is_some();
    // a framework-dependent apphost keeps its runtimeconfig beside it (the controller reads that
    // file); only one embedded in a single-file bundle is seen here
    let Some(v) =
        dotted_after(head, b"\"tfm\": \"net").or_else(|| dotted_after(head, b"\"tfm\":\"net"))
    else {
        return;
    };
    let id = if desktop {
        "dotnet-desktop-runtime"
    } else {
        "dotnet-runtime"
    };
    add_need(needs, id.into(), Some(v), "apphost runtimeconfig");
}

fn program_needs(pe: &Pe, head: &[u8]) -> Vec<Need> {
    let mut needs = Vec::new();
    let a = arch(pe.machine);
    let mut n = 0;
    for d in Imports::new(pe).chain(DelayImports::new(pe)) {
        let Ok(d) = d else { break };
        n += 1;
        if n > MAX_DLLS {
            break;
        }
        let name = String::from_utf8_lossy(d.dll).to_ascii_lowercase();
        let stem = name.strip_suffix(".dll").unwrap_or(&name);
        let shown = String::from_utf8_lossy(d.dll).into_owned();
        if let Some((year, debug)) = vc_runtime(stem) {
            let (id, v) = if debug {
                ("vc-debug-runtime".to_string(), year.to_string())
            } else if year == 2015 {
                (
                    a.map_or("vcredist".into(), |a| format!("vcredist-{a}")),
                    "2015-2022".into(),
                )
            } else {
                (
                    a.map_or(format!("vcredist{year}"), |a| format!("vcredist{year}-{a}")),
                    year.to_string(),
                )
            };
            add_need(&mut needs, id, Some(v), &shown);
        } else if let Some(id) = redist_for_dll(stem) {
            add_need(&mut needs, id.into(), None, &shown);
        }
    }
    clr_needs(pe, &mut needs);
    if pe.dir(dir::COM_DESCRIPTOR).is_none_or(|d| d.rva == 0) {
        apphost_needs(head, &mut needs);
    }
    needs
}

fn msi_intel(b: &Budget) -> Intel {
    let mut read_at = |off: u64, buf: &mut [u8]| b.fill(off, buf);
    let Some(m) = msi::package(&mut read_at, b.size()) else {
        return Intel {
            installer: Some(Installer {
                kind: "msi",
                silent: vec![step("msiexec", &["/i", "{file}", "/qn", "/norestart"])],
                note: Some("package tables not readable: maybe not a Windows Installer package"),
                ..Installer::default()
            }),
            ..Intel::default()
        };
    };
    // a patch (.msp), a transform (.mst), an Office or Outlook document: not an installer
    let sure = m.clsid == msi::MSI_CLSID;
    if !sure && (m.other_class() || m.product_version.is_none()) {
        return Intel::default();
    }
    let summary = m.summary.unwrap_or_default();
    Intel {
        installer: Some(Installer {
            kind: "msi",
            version: m.app.as_deref().and_then(clean),
            product: m
                .product_name
                .or(summary.subject)
                .as_deref()
                .and_then(clean),
            product_version: m.product_version.as_deref().and_then(clean),
            manufacturer: m.manufacturer.or(summary.author).as_deref().and_then(clean),
            platform: summary.platform.map(str::to_string),
            silent: vec![step("msiexec", &["/i", "{file}", "/qn", "/norestart"])],
            sure,
            note: (!sure).then_some("no Windows Installer class on the root storage"),
            ..Installer::default()
        }),
        ..Intel::default()
    }
}

/// Look at `head` (the file's first bytes) and, through `at`, at most [`POS_MAX`] more bytes
/// anywhere in the file.
pub(crate) fn analyze(head: &[u8], at: &dyn At) -> Intel {
    let head = &head[..head.len().min(HEAD)];
    let b = Budget::new(at, POS_MAX);
    if head.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        return msi_intel(&b);
    }
    if !head.starts_with(b"MZ") {
        return Intel::default();
    }
    let Ok(pe) = Pe::parse(head) else {
        return Intel::default();
    };
    let overlay = pe
        .sections()
        .iter()
        .map(|s| (s.raw_ptr as usize).saturating_add(s.raw_size as usize))
        .max()
        .unwrap_or(0);
    let vs = |k: &str| vmmate_pe::resource::version_string(&pe, k).and_then(|s| clean(&s));
    let mut intel = Intel::default();
    let mut ins = if pe.sections().iter().any(|s| s.name_str() == b".wixburn") {
        Some(Installer {
            kind: "wix-burn",
            silent: vec![step("{file}", &["/install", "/quiet", "/norestart"])],
            sure: true,
            ..Installer::default()
        })
    } else if let Some(flags) = nsis_flags(head, overlay) {
        Some(Installer {
            kind: "nsis",
            version: version_after(head, b"Nullsoft Install System v"),
            flavor: (flags & 1 != 0).then_some("uninstaller"),
            silent: if flags & 1 != 0 {
                Vec::new()
            } else {
                vec![step("{file}", &["/S"])]
            },
            sure: flags & 1 == 0,
            note: (flags & 1 != 0)
                .then_some("an NSIS uninstaller: never run unattended (it removes the program)"),
            ..Installer::default()
        })
    } else if pe
        .sections()
        .iter()
        .filter(|s| s.name_str() == b".rsrc")
        .any(|s| {
            let o = s.raw_ptr as usize;
            head.get(o..o.saturating_add(s.raw_size as usize).min(head.len()))
                .is_some_and(|r| find(r, b"rDlPtS\xcd\xe6\xd7\x7b\x0b\x2a").is_some())
        })
        || head
            .get(overlay..)
            .is_some_and(|o| o.starts_with(b"Inno Setup Setup Data ("))
    {
        Some(Installer {
            kind: "inno",
            version: version_after(head, b"Inno Setup Setup Data ("),
            silent: vec![step(
                "{file}",
                &["/SP-", "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"],
            )],
            sure: true,
            ..Installer::default()
        })
    } else if let Some((i, bundled)) = installshield(&pe, head, &b, overlay) {
        intel.bundled = bundled;
        Some(i)
    } else {
        None
    };
    if ins.is_none() {
        let first_raw = pe
            .sections()
            .iter()
            .map(|s| s.raw_ptr as usize)
            .min()
            .unwrap_or(0);
        let iexpress_cab = rcdata_loc(&pe, "CABINET");
        let cab_list: Vec<String> = match iexpress_cab {
            Some((rva, size)) => rva_bytes(&pe, &b, rva, size, CAB_TABLE_MAX)
                .and_then(|c| cab_names(&c))
                .unwrap_or_default(),
            None => cabs_in(head.get(first_raw..).unwrap_or_default())
                .into_iter()
                .flatten()
                .collect(),
        };
        let base = |n: &String| {
            n.rsplit(['/', '\\'])
                .next()
                .unwrap_or(n)
                .to_ascii_lowercase()
        };
        let has = |want: &str| cab_list.iter().any(|n| base(n) == want);
        for n in &cab_list {
            if redist_name(&base(n)) {
                push_name(&mut intel.bundled, &base(n));
            }
        }
        let runprogram = rcdata(&pe, &b, "RUNPROGRAM", 1024)
            .and_then(|r| ascii_text(&r))
            .filter(|r| r != "<None>");
        ins = if iexpress_cab.is_some() && rcdata_loc(&pe, "RUNPROGRAM").is_some() {
            let dx = has("dxsetup.exe");
            // one package that RUNPROGRAM hands to msiexec: extract it, then install it quietly
            // (IExpress /Q hides only wextract's own UI; RUNPROGRAM runs as written, without /qn)
            let msis: Vec<String> = cab_list
                .iter()
                .map(|n| n.rsplit(['/', '\\']).next().unwrap_or(n).to_string())
                .filter(|n| n.to_ascii_lowercase().ends_with(".msi"))
                .collect();
            let msi = (msis.len() == 1
                && msis[0]
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                && runprogram.as_deref().is_some_and(|r| {
                    let r = r.to_ascii_lowercase();
                    r.contains("msiexec") && r.contains(&msis[0].to_ascii_lowercase())
                }))
            .then(|| msis[0].clone());
            let (silent, sure) = if dx {
                (
                    vec![
                        step("{file}", &["/Q", "/T:{dir}"]),
                        step("{dir}\\DXSETUP.exe", &["/silent"]),
                    ],
                    true,
                )
            } else if let Some(m) = &msi {
                (
                    vec![
                        step("{file}", &["/Q", "/C", "/T:{dir}"]),
                        Step {
                            program: "msiexec".into(),
                            args: vec![
                                "/i".into(),
                                format!("{{dir}}\\{m}"),
                                "/qn".into(),
                                "/norestart".into(),
                            ],
                        },
                    ],
                    true,
                )
            } else {
                (vec![step("{file}", &["/Q"])], false)
            };
            Some(Installer {
                kind: "iexpress",
                silent,
                sure,
                note: (!sure).then_some(
                    "IExpress /Q hides only the extraction; the program it runs may show its own UI",
                ),
                runs: runprogram,
                product: rcdata(&pe, &b, "TITLE", 1024).and_then(|t| ascii_text(&t)),
                ..Installer::default()
            })
        } else if pe
            .sections()
            .iter()
            .any(|s| s.name_str().starts_with(b".boxld"))
        {
            Some(Installer {
                kind: "ms-box",
                silent: vec![step("{file}", &["/q", "/norestart"])],
                sure: true,
                ..Installer::default()
            })
        } else if has("setupengine.dll") && has("setupui.dll") {
            Some(Installer {
                kind: "ms-chainer",
                silent: vec![step("{file}", &["/q", "/norestart"])],
                sure: true,
                ..Installer::default()
            })
        } else if has("install.exe") && cab_list.iter().any(|n| base(n).ends_with(".msi")) {
            Some(Installer {
                kind: "ms-sfx",
                silent: vec![step("{file}", &["/q"])],
                sure: true,
                ..Installer::default()
            })
        } else if vs("InternalName").as_deref() == Some("7zipInstall") {
            Some(Installer {
                kind: "7zip-install",
                silent: vec![step("{file}", &["/S"])],
                sure: true,
                ..Installer::default()
            })
        } else if vs("ProductName").as_deref() == Some("OpenAL Installer") {
            Some(Installer {
                kind: "oalinst",
                silent: vec![step("{file}", &["/s"])],
                sure: true,
                ..Installer::default()
            })
        } else if let Some(o) = head.get(overlay..) {
            let cfg = o.starts_with(b";!@Install@!UTF-8!").then(|| {
                let end =
                    find(&o[..o.len().min(8192)], b";!@InstallEnd@!").unwrap_or(o.len().min(8192));
                String::from_utf8_lossy(&o[..end]).into_owned()
            });
            (cfg.is_some() || o.starts_with(b"7z\xbc\xaf\x27\x1c")).then(|| Installer {
                kind: "7z-sfx",
                runs: cfg.as_deref().and_then(|c| {
                    sfx_value(c, "RunProgram").or_else(|| sfx_value(c, "ExecuteFile"))
                }),
                // no unattended switch of its own: it shows its extract dialog and then the program
                // it runs opens its windows (TrackMania Nations Forever's wrapper)
                note: Some(
                    "a 7z self-extractor: not silent (it has no unattended switch, and the program it runs opens its own windows)",
                ),
                ..Installer::default()
            })
        } else {
            None
        };
    }
    match ins {
        Some(mut i) => {
            i.product = i.product.take().or_else(|| vs("ProductName"));
            i.product_version = vs("ProductVersion");
            intel.installer = Some(i);
        }
        None => intel.needs = program_needs(&pe, head),
    }
    intel
}

/// [`analyze`] of a whole file in memory (the fuzz target and tests; the controller uses
/// [`crate::installer_intel_file`], which reads only what it needs).
pub fn installer_intel(data: &[u8]) -> Intel {
    analyze(data, &data)
}
