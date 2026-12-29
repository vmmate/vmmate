//! Static inspection of an installer or program: what the bytes say, without running anything.
//! Input is the start of the file (the caller reads at most [`crate::HEAD_MAX`]); everything is
//! bounds-checked by `vmmate-pe` and capped here.

use serde::Serialize;
use vmmate_pe::Pe;
use vmmate_pe::image::dir;
use vmmate_pe::imports::{DelayImports, Imports};

/// Most imported DLL names looked at (static + delay).
const MAX_DLLS: usize = 512;
/// Bytes scanned for markers (anti-cheat, installer kinds, WPF).
pub const SCAN_MAX: usize = 16 << 20;
/// Longest version string kept.
const MAX_VERSION_TEXT: usize = 128;

/// What the file shows.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Facts {
    /// "pe", "msi", "zip", "7z" or "other".
    pub format: &'static str,
    /// "x86", "x64", "arm64", "arm64ec", "arm64x", "arm32", "ia64" or "0x...." (PE; an MSI's
    /// summary platform).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dll: bool,
    /// "gui", "console", "native" (a driver), "efi" or "other".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subsystem: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dotnet: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub wpf: bool,
    /// Graphics APIs it links: d3d12, d3d11, d3d10, d3d9, d3d8, ddraw, opengl, vulkan.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub graphics: Vec<&'static str>,
    /// Anti-cheat systems named in it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub anti_cheat: Vec<&'static str>,
    /// Store/launcher SDKs it links: steam, epic, ubisoft, rockstar.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub launchers: Vec<&'static str>,
    /// nsis, inno, installshield, wix-burn, 7z-sfx, msi, zip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installer: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub company_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_version: Option<String>,
    /// An MSI's package code (its summary's Revision Number: one GUID per built package).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_code: Option<String>,
    /// Why the PE headers or tables could not be read (the rest is best effort).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<String>,
}

/// (lower-case marker, what it means). Matched case-insensitively.
const ANTI_CHEAT: &[(&[u8], &str)] = &[
    (b"easyanticheat", "EasyAntiCheat"),
    (b"battleye", "BattlEye"),
    (b"beclient_x64", "BattlEye"),
    (b"beservice", "BattlEye"),
    (b"vgk.sys", "Riot Vanguard"),
    (b"riot vanguard", "Riot Vanguard"),
    (b"xigncode", "XIGNCODE3"),
    (b"npggnt", "nProtect GameGuard"),
    (b"gameguard.des", "nProtect GameGuard"),
    (b"mhyprot", "mhyprot"),
    (b"pnkbstr", "PunkBuster"),
];

const INSTALLER: &[(&[u8], &str)] = &[
    (b"nullsoft.nsis", "nsis"),
    (b"nullsoftinst", "nsis"),
    (b"inno setup setup data", "inno"),
    (b"innosetupldrwindow", "inno"),
    (b"installshield", "installshield"),
];

const WPF: &[u8] = b"presentationframework";
const SEVENZ: &[u8] = b"7z\xbc\xaf\x27\x1c";

/// Kernel-mode anti-cheat (needs a Windows kernel driver), as opposed to user-mode ones that
/// vendors support only on Windows (and Linux/Proton when a game opts in).
pub(crate) fn kernel_anti_cheat(name: &str) -> bool {
    matches!(
        name,
        "Riot Vanguard" | "nProtect GameGuard" | "XIGNCODE3" | "mhyprot"
    )
}

fn machine_name(m: u16) -> String {
    match m {
        0x14c => "x86".into(),
        0x8664 => "x64".into(),
        0xaa64 => "arm64".into(),
        0xa641 => "arm64ec".into(),
        0xa64e => "arm64x".into(),
        0x1c0 | 0x1c2 | 0x1c4 => "arm32".into(),
        0x200 => "ia64".into(),
        m => format!("0x{m:04x}"),
    }
}

fn subsystem_name(s: u16) -> &'static str {
    match s {
        1 => "native",
        2 => "gui",
        3 => "console",
        10..=13 => "efi",
        _ => "other",
    }
}

/// Text from the file, made safe to show: control and invisible formatting characters dropped
/// (bidi overrides could make a name read as something else), length capped.
fn clean(s: &str) -> Option<String> {
    let t: String = s
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' | '\u{00ad}')
        })
        .take(MAX_VERSION_TEXT)
        .collect();
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

#[cfg(test)]
pub(crate) fn clean_for_test(s: &str) -> Option<String> {
    clean(s)
}

fn push<T: PartialEq>(v: &mut Vec<T>, x: T) {
    if !v.contains(&x) {
        v.push(x);
    }
}

fn dll_signals(f: &mut Facts, dll: &[u8]) {
    let d: Vec<u8> = dll.iter().map(u8::to_ascii_lowercase).collect();
    let d = d.as_slice();
    let g = match d {
        b"d3d12.dll" => Some("d3d12"),
        b"d3d11.dll" => Some("d3d11"),
        b"d3d10.dll" | b"d3d10_1.dll" => Some("d3d10"),
        b"d3d9.dll" => Some("d3d9"),
        b"d3d8.dll" => Some("d3d8"),
        b"ddraw.dll" => Some("ddraw"),
        b"opengl32.dll" => Some("opengl"),
        b"vulkan-1.dll" => Some("vulkan"),
        _ => None,
    };
    if let Some(g) = g {
        push(&mut f.graphics, g);
    }
    let l = match d {
        b"steam_api.dll" | b"steam_api64.dll" => Some("steam"),
        b"eossdk-win64-shipping.dll" | b"eossdk-win32-shipping.dll" => Some("epic"),
        b"uplay_r1_loader64.dll" | b"uplay_r1_loader.dll" | b"upc_r2_loader64.dll" => {
            Some("ubisoft")
        }
        b"socialclub.dll" => Some("rockstar"),
        _ => None,
    };
    if let Some(l) = l {
        push(&mut f.launchers, l);
    }
    if d == b"mscoree.dll" {
        f.dotnet = true;
    }
}

/// One pass over `data` for every marker (case-insensitive ASCII), indexed by first byte.
fn scan(f: &mut Facts, data: &[u8]) {
    let data = &data[..data.len().min(SCAN_MAX)];
    let mut table: [Vec<(&[u8], u8, usize)>; 256] = std::array::from_fn(|_| Vec::new());
    // kind: 0 anti-cheat, 1 installer, 2 wpf; index into the list
    for (i, (m, _)) in ANTI_CHEAT.iter().enumerate() {
        table[m[0] as usize].push((m, 0, i));
    }
    for (i, (m, _)) in INSTALLER.iter().enumerate() {
        table[m[0] as usize].push((m, 1, i));
    }
    table[WPF[0] as usize].push((WPF, 2, 0));
    for i in 0..data.len() {
        let b = data[i].to_ascii_lowercase();
        for &(m, kind, idx) in &table[b as usize] {
            let Some(w) = data.get(i..i + m.len()) else {
                continue;
            };
            if !w.eq_ignore_ascii_case(m) {
                continue;
            }
            match kind {
                0 => push(&mut f.anti_cheat, ANTI_CHEAT[idx].1),
                1 => {
                    if f.installer.is_none() {
                        f.installer = Some(INSTALLER[idx].1);
                    }
                }
                _ => f.wpf = f.dotnet,
            }
        }
    }
    if f.installer.is_none() && data.windows(SEVENZ.len()).any(|w| w == SEVENZ) {
        f.installer = Some("7z-sfx");
    }
}

/// An MSI's facts. The product name is the Property table's ProductName (the name Windows shows
/// for the installed product; predict.rs matches it as a PE's ProductName) or, without one, the
/// summary's Subject (often "<name> Installer"); an empty one or an unresolved build-time
/// placeholder ("#Description", "!(loc.Name)", "[ProductName]") names nothing. The version is
/// ProductVersion; the company is Author, else Manufacturer. Fields already known are kept (the
/// whole file fills in what the head lacked), except the name: a ProductName replaces one taken
/// from the Subject. A compound file of another class (a patch, a
/// transform, a document) is no installer: its format becomes "other".
fn msi_facts(f: &mut Facts, p: crate::msi::Package) {
    if p.other_class() {
        *f = Facts {
            format: "other",
            ..Facts::default()
        };
        return;
    }
    let named = |t: Option<String>| {
        t.and_then(|t| clean(&t))
            .filter(|t| !t.starts_with(['#', '[', '!']))
    };
    let text = |t: Option<String>| t.and_then(|t| clean(&t));
    let s = p.summary.unwrap_or_default();
    // the table's ProductName replaces a name the head took from the Subject (a large MSI's
    // Property streams lie past the head)
    f.product_name = named(p.product_name)
        .or_else(|| f.product_name.take())
        .or_else(|| named(s.subject));
    f.product_version = f.product_version.take().or_else(|| text(p.product_version));
    f.company_name = f
        .company_name
        .take()
        .or_else(|| text(s.author))
        .or_else(|| text(p.manufacturer));
    f.machine = f.machine.take().or(s.platform.map(str::to_string));
    f.package_code = f.package_code.take().or_else(|| text(s.package_code));
}

/// Fill an MSI's facts from the whole file when its start (`inspect`'s input) did not hold all
/// of them (the Property table gives the version, so a head without it is read again):
/// `read_at(offset, buf)` reads the file (at most [`crate::msi::READ_BUDGET`] bytes in all),
/// `len` is its length.
#[cfg(unix)]
pub(crate) fn msi_from_file(
    f: &mut Facts,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> bool,
    len: u64,
) {
    if f.format != "msi" || f.product_version.is_some() {
        return;
    }
    if let Some(p) = crate::msi::package(read_at, len) {
        msi_facts(f, p);
    }
}

/// Inspect the start of a file (`data`: at most [`crate::HEAD_MAX`] bytes are enough).
pub fn inspect(data: &[u8]) -> Facts {
    let mut f = Facts {
        format: "other",
        ..Facts::default()
    };
    if data.starts_with(crate::msi::MAGIC) {
        f.format = "msi";
        f.installer = Some("msi");
        if let Some(p) = crate::msi::package_of(data) {
            msi_facts(&mut f, p);
        }
        return f;
    }
    if data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06") {
        f.format = "zip";
        f.installer = Some("zip");
        return f;
    }
    if data.starts_with(SEVENZ) {
        f.format = "7z";
        f.installer = Some("7z-sfx");
        return f;
    }
    if !data.starts_with(b"MZ") {
        return f;
    }
    f.format = "pe";
    match Pe::parse(data) {
        Ok(pe) => {
            f.machine = Some(machine_name(pe.machine));
            f.dll = pe.is_dll();
            f.subsystem = Some(subsystem_name(pe.subsystem));
            if pe.dir(dir::COM_DESCRIPTOR).is_some_and(|d| d.rva != 0) {
                f.dotnet = true;
            }
            if pe.sections().iter().any(|s| s.name_str() == b".wixburn") {
                f.installer = Some("wix-burn");
            }
            let mut n = 0;
            for d in Imports::new(&pe).chain(DelayImports::new(&pe)) {
                let Ok(d) = d else { break };
                dll_signals(&mut f, d.dll);
                n += 1;
                if n >= MAX_DLLS {
                    break;
                }
            }
            f.product_name =
                vmmate_pe::resource::version_string(&pe, "ProductName").and_then(|s| clean(&s));
            f.file_description =
                vmmate_pe::resource::version_string(&pe, "FileDescription").and_then(|s| clean(&s));
            f.product_version =
                vmmate_pe::resource::version_string(&pe, "ProductVersion").and_then(|s| clean(&s));
            f.company_name =
                vmmate_pe::resource::version_string(&pe, "CompanyName").and_then(|s| clean(&s));
            f.file_version =
                vmmate_pe::resource::version_string(&pe, "FileVersion").and_then(|s| clean(&s));
        }
        Err(e) => {
            f.parse_error = Some(format!("{e:?}").chars().take(160).collect());
            // the COFF machine is readable even when a table is not
            let lfanew = data
                .get(0x3c..0x40)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
            if let Some(m) = lfanew
                .and_then(|l| data.get(l..l.checked_add(6)?))
                .filter(|h| h.starts_with(b"PE\0\0"))
            {
                f.machine = Some(machine_name(u16::from_le_bytes([m[4], m[5]])));
            }
        }
    }
    scan(&mut f, data);
    f
}
