//! The Visual C++ 2015-2022 runtime in System32 as an x86-64 process loads it (see
//! docs/designs/alters-start.md): which of the redistributable's DLLs import a partner the loader
//! cannot give them.
//!
//! On an ARM64 Windows (and vmmate's arm64 engines) both VC++ bundles lay down the ARM64 runtime:
//! ARM64X `vcruntime140`/`msvcp140` (machine ARM64, an ARM64EC view for x64 code) and an ARM64EC
//! `vcruntime140_1` (machine AMD64), all in System32. An x64 process takes each
//! file by one rule: machine AMD64, or an ARM64X through its EC view; a Wine placeholder means
//! Wine's builtin. A native runtime DLL whose partner is missing (or only for another machine)
//! fails its import with STATUS_DLL_NOT_FOUND (c0000135), and a program that probes the runtime
//! with LoadLibrary (UE's BootstrapPackagedGame) stops at its "install the prerequisites" dialog.
//! The static import check never sees that: the probe is dynamic.
//!
//! Pure and bounded: the caller reads the files (capped at [`MAX_FILE`]), this module parses them.

use serde::Serialize;
use vmmate_pe::Pe;
use vmmate_pe::image::machine;
use vmmate_pe::imports::Imports;

/// Windows Installer as the controller starts it: a full `C:\` path (a bare name is no guest path
/// the controller can map; VMMate's `fetch::MSIEXEC`).
pub const MSIEXEC: &str = "C:\\windows\\system32\\msiexec.exe";

/// The DLLs the VC++ 2015-2022 x64/arm64 redistributable installs into System32 (lower case).
pub const RUNTIME: &[&str] = &[
    "vcruntime140.dll",
    "vcruntime140_1.dll",
    "msvcp140.dll",
    "msvcp140_1.dll",
    "msvcp140_2.dll",
    "msvcp140_atomic_wait.dll",
    "msvcp140_codecvt_ids.dll",
    "concrt140.dll",
    "vccorlib140.dll",
    "vcomp140.dll",
];

/// Largest runtime DLL read (the ARM64X msvcp140 is ~7 MB).
pub const MAX_FILE: u64 = 64 << 20;

/// What an x86-64 process finds in System32 under one runtime DLL's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    /// No such file (or not a regular file).
    Absent,
    /// Wine's placeholder: the loader maps Wine's builtin.
    Wine,
    /// A native image an x64 process maps (AMD64, ARM64EC, or ARM64X through its EC view).
    Native,
    /// A native image for another machine only (plain ARM64, i386), or not a PE image.
    Foreign,
}

/// A runtime DLL in System32 that an x64 process maps natively and whose runtime import fails.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Broken {
    /// The importer (lower case), e.g. `vcruntime140_1.dll`.
    pub importer: &'static str,
    /// The import it cannot resolve (lower case), e.g. `vcruntime140.dll`.
    pub partner: String,
    /// What System32 holds under the partner's name.
    pub found: Slot,
}

fn is_wine_stub(bytes: &[u8]) -> bool {
    let Some(&[a, b, c, d]) = bytes.get(0x3c..0x40) else {
        return false;
    };
    let lfanew = u32::from_le_bytes([a, b, c, d]) as usize;
    let stub = &bytes[..lfanew.min(bytes.len()).min(4096)];
    [&b"Wine placeholder DLL"[..], b"Wine builtin DLL"]
        .iter()
        .any(|m| stub.windows(m.len()).any(|w| w == *m))
}

/// The image an x64 process maps from `pe`: itself when AMD64 (ARM64EC included), the EC view
/// of an ARM64X, else None.
fn x64_view<'a>(pe: &Pe<'a>) -> Option<Pe<'a>> {
    if pe.machine == machine::AMD64 {
        return Some(pe.clone());
    }
    vmmate_pe::arm64x::ec_view(pe)
}

/// The slot `bytes` (None: no file) fills for an x64 process.
pub fn slot(bytes: Option<&[u8]>) -> Slot {
    let Some(b) = bytes else {
        return Slot::Absent;
    };
    if is_wine_stub(b) {
        return Slot::Wine;
    }
    match Pe::parse(b) {
        Ok(pe) if x64_view(&pe).is_some() => Slot::Native,
        _ => Slot::Foreign,
    }
}

/// The runtime DLLs in System32 an x64 process maps natively whose imports of other runtime DLLs
/// fail there, in [`RUNTIME`] order. `read(name)` returns a System32 file's bytes (lower-case
/// name; None when absent), at most [`MAX_FILE`]. Only native importers count: Wine's builtins
/// import Wine's.
pub fn broken_pairs(mut read: impl FnMut(&str) -> Option<Vec<u8>>) -> Vec<Broken> {
    let files: Vec<(&'static str, Option<Vec<u8>>)> =
        RUNTIME.iter().map(|n| (*n, read(n))).collect();
    let mut out: Vec<Broken> = vec![];
    for (importer, bytes) in &files {
        let Some(Ok(pe)) = bytes.as_deref().map(Pe::parse) else {
            continue;
        };
        if bytes.as_deref().is_some_and(is_wine_stub) {
            continue;
        }
        let Some(view) = x64_view(&pe) else {
            continue;
        };
        for imp in Imports::new(&view).flatten() {
            let mut partner = String::from_utf8_lossy(imp.dll).to_ascii_lowercase();
            if !partner.contains('.') {
                partner.push_str(".dll");
            }
            let Some((_, b)) = files.iter().find(|(n, _)| **n == partner) else {
                continue;
            };
            let found = slot(b.as_deref());
            if matches!(found, Slot::Absent | Slot::Foreign)
                && !out
                    .iter()
                    .any(|x| x.importer == *importer && x.partner == partner)
            {
                out.push(Broken {
                    importer,
                    partner,
                    found,
                });
            }
        }
    }
    out
}

/// How one registered VC++ runtime is repaired: its Burn bundle's own `/repair` (the bundle carries
/// every package's payload), or Windows Installer's "reinstall missing files" on an MSI product
/// (`/fp`, from the source the product registered).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Repair {
    /// The Uninstall entry's DisplayName, e.g. `Microsoft Visual C++ v14 Redistributable (x64) - 14.51.36247`.
    pub name: String,
    /// The program, a Windows path: the bundle's cached exe, or `msiexec.exe`.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
}

/// A product code exactly as MSI writes one, upper-cased; None for anything else.
fn product_code(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let ok = b.len() == 38
        && b[0] == b'{'
        && b[37] == b'}'
        && b[1..37].iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    ok.then(|| s.to_ascii_uppercase())
}

/// A Burn bundle's cached exe as Burn registers it (`C:\ProgramData\Package Cache\{id}\<name>.exe`, the
/// name letters, digits, `.`, `_` and `-` only: it goes on a command line); None for anything else.
fn bundle_exe(p: &str) -> Option<String> {
    const ROOT: &str = "c:\\programdata\\package cache\\";
    let rest = p
        .get(..ROOT.len())
        .filter(|h| h.eq_ignore_ascii_case(ROOT))
        .map(|_| &p[ROOT.len()..])?;
    let (id, file) = rest.split_once('\\')?;
    let ok = product_code(id).is_some()
        && file.len() > 4
        && file.len() <= 64
        && file.to_ascii_lowercase().ends_with(".exe")
        && file
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
    ok.then(|| p.to_string())
}

/// The repairs for the VC++ 14.x runtimes Wine's `system.reg` text registers, in order: the Burn
/// bundles (`Microsoft Visual C++ … Redistributable … - 14.…` with a valid BundleCachePath, either
/// registry view; x64 before x86), then the MSI runtime products (native view, `WindowsInstaller` 1,
/// `Microsoft Visual C++ … Runtime - 14.…`; the ARM64 runtime first: both bundles install it on ARM64).
/// At most 16.
pub fn repairs(system_reg: &str) -> Vec<Repair> {
    const KEYS: [&str; 2] = [
        "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\",
        "[Software\\\\Wow6432Node\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\",
    ];
    struct Key {
        code: String,
        native: bool,
        name: Option<String>,
        msi: bool,
        cache: Option<String>,
    }
    let unescape = |v: &str| v.strip_suffix('"').map(|v| v.replace("\\\\", "\\"));
    let mut keys: Vec<Key> = vec![];
    let mut cur: Option<Key> = None;
    for line in system_reg.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with('[') {
            keys.extend(cur.take());
            cur = KEYS.iter().enumerate().find_map(|(i, k)| {
                let code = product_code(line.strip_prefix(k)?.split_once(']')?.0)?;
                Some(Key {
                    code,
                    native: i == 0,
                    name: None,
                    msi: false,
                    cache: None,
                })
            });
            continue;
        }
        let Some(k) = cur.as_mut() else {
            continue;
        };
        if let Some(v) = line.strip_prefix("\"DisplayName\"=\"") {
            k.name = unescape(v);
        } else if let Some(v) = line.strip_prefix("\"BundleCachePath\"=\"") {
            k.cache = unescape(v).and_then(|v| bundle_exe(&v));
        } else if line == "\"WindowsInstaller\"=dword:00000001" {
            k.msi = true;
        }
    }
    keys.extend(cur.take());
    let vc = |n: &str, kind: &str| {
        n.starts_with("Microsoft Visual C++ ") && n.contains(kind) && n.contains(" - 14.")
    };
    let mut bundles: Vec<Repair> = vec![];
    let mut msis: Vec<Repair> = vec![];
    for k in keys {
        let Some(name) = k.name else { continue };
        if let Some(exe) = k.cache.filter(|_| vc(&name, " Redistributable")) {
            if !bundles.iter().any(|b| b.program == exe) {
                bundles.push(Repair {
                    name,
                    program: exe,
                    args: ["/repair", "/quiet", "/norestart"]
                        .map(String::from)
                        .to_vec(),
                });
            }
        } else if k.native
            && k.msi
            && vc(&name, " Runtime")
            && !msis.iter().any(|m| m.args[1] == k.code)
        {
            msis.push(Repair {
                name,
                program: MSIEXEC.into(),
                args: vec!["/fp".into(), k.code, "/qn".into(), "/norestart".into()],
            });
        }
    }
    bundles.sort_by_key(|b| !b.name.contains("(x64)"));
    msis.sort_by_key(|m| !m.name.contains(" Arm64 "));
    bundles.extend(msis);
    bundles.truncate(16);
    bundles
}

/// The runtime files' identity for a failed repair's marker: each of [`RUNTIME`] with its size and
/// modification time (`stat` gives them; None when absent). A repair that changed nothing is not
/// retried until this changes (an installer touched the runtime).
pub fn runtime_key(mut stat: impl FnMut(&str) -> Option<(u64, i128)>) -> String {
    RUNTIME
        .iter()
        .map(|n| match stat(n) {
            Some((len, mtime)) => format!("{n}={len}@{mtime}"),
            None => format!("{n}=-"),
        })
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x1_8000_0000;
    const MS: &[u8] = b"This program cannot be run in DOS mode";

    /// A PE32+ DLL of `mach` importing one function from each of `imports`, DOS stub `stub`; with
    /// `ec`, an ARM64X: a load configuration with CHPE metadata and an ARM64X value relocation that
    /// gives the EC view machine AMD64 (what Microsoft's arm64 vcruntime140/msvcp140 carry).
    fn dll(mach: u16, imports: &[&str], stub: &[u8], ec: bool) -> Vec<u8> {
        const SECT: u32 = 0x1000;
        const RAW: usize = 0x400;
        const IMP: u32 = 0x400;
        let lfanew = 0x80usize;
        let opt = lfanew + 24;
        let st = opt + 240;
        let mut desc = vec![];
        let mut tail = vec![];
        let tail_rva = SECT + IMP + (imports.len() as u32 + 1) * 20;
        let pad = |t: &mut Vec<u8>| t.resize(t.len().div_ceil(8) * 8, 0);
        for name in imports {
            let name_rva = tail_rva + tail.len() as u32;
            tail.extend_from_slice(name.as_bytes());
            tail.push(0);
            pad(&mut tail);
            let hint_rva = tail_rva + tail.len() as u32;
            tail.extend_from_slice(b"\0\0f\0");
            pad(&mut tail);
            let thunk_rva = tail_rva + tail.len() as u32;
            tail.extend_from_slice(&u64::from(hint_rva).to_le_bytes());
            tail.extend_from_slice(&0u64.to_le_bytes());
            let mut d = [0u8; 20];
            d[0..4].copy_from_slice(&thunk_rva.to_le_bytes());
            d[12..16].copy_from_slice(&name_rva.to_le_bytes());
            d[16..20].copy_from_slice(&thunk_rva.to_le_bytes());
            desc.extend_from_slice(&d);
        }
        desc.extend_from_slice(&[0u8; 20]);
        let mut body = vec![0u8; IMP as usize];
        body.extend_from_slice(&desc);
        body.extend_from_slice(&tail);
        if ec {
            // IMAGE_LOAD_CONFIG_DIRECTORY64 at +0: Size, DynamicValueRelocTable (VA) at 0xc0,
            // CHPEMetadataPointer (VA) at 0xc8; the DVRT at +0x200, CHPE metadata at +0x300
            body[0..4].copy_from_slice(&0x140u32.to_le_bytes());
            body[0xc0..0xc8].copy_from_slice(&(BASE + u64::from(SECT) + 0x200).to_le_bytes());
            body[0xc8..0xd0].copy_from_slice(&(BASE + u64::from(SECT) + 0x300).to_le_bytes());
            let machine_rva = (lfanew + 4) as u16;
            let mut block = vec![];
            block.extend_from_slice(&0u32.to_le_bytes());
            block.extend_from_slice(&12u32.to_le_bytes());
            // IMAGE_DVRT_ARM64X_FIXUP_RECORD: Offset:12, Type:2 (1 = value), Size:2 (1 = 2 bytes)
            block.extend_from_slice(&(machine_rva | 1 << 12 | 1 << 14).to_le_bytes());
            block.extend_from_slice(&machine::AMD64.to_le_bytes());
            let mut t = vec![];
            t.extend_from_slice(&1u32.to_le_bytes());
            t.extend_from_slice(&(12 + block.len() as u32).to_le_bytes());
            t.extend_from_slice(&6u64.to_le_bytes()); // IMAGE_DYNAMIC_RELOCATION_ARM64X
            t.extend_from_slice(&(block.len() as u32).to_le_bytes());
            t.extend_from_slice(&block);
            body[0x200..0x200 + t.len()].copy_from_slice(&t);
        }
        let raw_len = body.len().div_ceil(0x200) * 0x200;
        let mut v = vec![0u8; RAW + raw_len];
        v[0..2].copy_from_slice(b"MZ");
        v[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
        v[0x40..0x40 + stub.len()].copy_from_slice(stub);
        v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        let w16 = |v: &mut [u8], o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
        let w32 = |v: &mut [u8], o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
        let fh = lfanew + 4;
        w16(&mut v, fh, mach);
        w16(&mut v, fh + 2, 1);
        w16(&mut v, fh + 16, 240);
        w16(&mut v, fh + 18, 0x2022);
        w16(&mut v, opt, 0x20b);
        v[opt + 24..opt + 32].copy_from_slice(&BASE.to_le_bytes());
        w32(&mut v, opt + 32, 0x1000);
        w32(&mut v, opt + 36, 0x200);
        w32(
            &mut v,
            opt + 56,
            SECT + (body.len() as u32).div_ceil(0x1000) * 0x1000,
        );
        w32(&mut v, opt + 60, RAW as u32);
        w32(&mut v, opt + 108, 16);
        let dd = opt + 112;
        w32(&mut v, dd + 8, SECT + IMP);
        w32(&mut v, dd + 12, desc.len() as u32);
        if ec {
            w32(&mut v, dd + 10 * 8, SECT);
            w32(&mut v, dd + 10 * 8 + 4, 0x140);
        }
        v[st..st + 5].copy_from_slice(b".data");
        w32(&mut v, st + 8, body.len() as u32);
        w32(&mut v, st + 12, SECT);
        w32(&mut v, st + 16, raw_len as u32);
        w32(&mut v, st + 20, RAW as u32);
        v[RAW..RAW + body.len()].copy_from_slice(&body);
        v
    }

    /// Microsoft's runtime as an ARM64 Windows gets it from either bundle.
    fn redist() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            (
                "vcruntime140.dll",
                dll(machine::ARM64, &["KERNEL32.dll"], MS, true),
            ),
            (
                "vcruntime140_1.dll",
                dll(
                    machine::AMD64,
                    &["VCRUNTIME140.dll", "KERNEL32.dll"],
                    MS,
                    false,
                ),
            ),
            (
                "msvcp140.dll",
                dll(
                    machine::ARM64,
                    &["VCRUNTIME140.dll", "api-ms-win-crt-runtime-l1-1-0.dll"],
                    MS,
                    true,
                ),
            ),
        ]
    }

    fn check(files: &[(&'static str, Vec<u8>)]) -> Vec<Broken> {
        broken_pairs(|n| files.iter().find(|(f, _)| *f == n).map(|(_, b)| b.clone()))
    }

    #[test]
    fn fixtures_parse_as_the_loader_sees_them() {
        let f = redist();
        let pe = Pe::parse(&f[0].1).unwrap();
        assert_eq!(pe.machine, machine::ARM64);
        assert_eq!(x64_view(&pe).map(|v| v.machine), Some(machine::AMD64));
        assert_eq!(slot(Some(&f[0].1)), Slot::Native, "ARM64X: its EC view");
        assert_eq!(slot(Some(&f[1].1)), Slot::Native, "ARM64EC: AMD64 header");
        let plain = dll(machine::ARM64, &[], MS, false);
        assert_eq!(
            slot(Some(&plain)),
            Slot::Foreign,
            "plain ARM64: not for x64"
        );
        let i386 = dll(machine::I386, &[], MS, false);
        assert_eq!(slot(Some(&i386)), Slot::Foreign);
        let wine = dll(machine::ARM64, &[], b"Wine builtin DLL", true);
        assert_eq!(slot(Some(&wine)), Slot::Wine);
        assert_eq!(slot(Some(b"MZ")), Slot::Foreign);
        assert_eq!(slot(None), Slot::Absent);
    }

    #[test]
    fn complete_runtime_has_no_gap() {
        assert_eq!(check(&redist()), vec![]);
        let wine = |m| dll(m, &["VCRUNTIME140.dll"], b"Wine placeholder DLL", false);
        assert_eq!(
            check(&[
                ("vcruntime140_1.dll", wine(machine::AMD64)),
                ("msvcp140.dll", wine(machine::AMD64)),
            ]),
            vec![],
            "a fresh prefix: Wine's placeholders only"
        );
        assert_eq!(check(&[]), vec![]);
    }

    /// The Alters: Microsoft's ARM64EC vcruntime140_1 without its vcruntime140.
    #[test]
    fn alters_missing_vcruntime140() {
        let mut f = redist();
        f.remove(0);
        assert_eq!(
            check(&f),
            vec![
                Broken {
                    importer: "vcruntime140_1.dll",
                    partner: "vcruntime140.dll".into(),
                    found: Slot::Absent,
                },
                Broken {
                    importer: "msvcp140.dll",
                    partner: "vcruntime140.dll".into(),
                    found: Slot::Absent,
                },
            ]
        );
    }

    #[test]
    fn partner_for_another_machine_or_wine_placeholder() {
        let mut f = redist();
        f[0].1 = dll(machine::ARM64, &[], MS, false);
        let b = check(&f);
        assert_eq!(b.len(), 2);
        assert!(
            b.iter()
                .all(|x| x.partner == "vcruntime140.dll" && x.found == Slot::Foreign)
        );
        f[0].1 = dll(machine::ARM64, &[], b"Wine placeholder DLL", false);
        assert_eq!(check(&f), vec![], "the loader takes Wine's builtin");
    }

    #[test]
    fn importer_an_x64_process_never_maps() {
        let f = vec![(
            "vcruntime140_1.dll",
            dll(machine::ARM64, &["VCRUNTIME140.dll"], MS, false),
        )];
        assert_eq!(check(&f), vec![]);
        let f = vec![(
            "vcruntime140_1.dll",
            dll(
                machine::AMD64,
                &["VCRUNTIME140.dll"],
                b"Wine builtin DLL",
                false,
            ),
        )];
        assert_eq!(check(&f), vec![], "Wine's builtin imports Wine's");
    }

    #[test]
    fn non_runtime_imports_and_garbage_are_ignored() {
        let f = vec![
            (
                "vcruntime140_1.dll",
                dll(machine::AMD64, &["KERNEL32.dll", "foo"], MS, false),
            ),
            ("msvcp140.dll", vec![0xffu8; 300]),
        ];
        assert_eq!(check(&f), vec![]);
    }

    #[test]
    fn repairs_from_system_reg() {
        let reg = "WINE REGISTRY Version 2\n\
[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{931a2cf0-2404-45ea-82f5-345735ae6a90}] 1762\n\
\"DisplayName\"=\"Microsoft Visual C++ 2022 X64 Minimum Runtime - 14.51.36247\"\n\
\"WindowsInstaller\"=dword:00000001\n\
\n\
[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{A26896FB-100F-4934-96F8-C03DBCF401D1}] 1762\n\
\"DisplayName\"=\"Microsoft Visual C++ 2022 Arm64 Runtime - 14.51.36247\"\n\
\"WindowsInstaller\"=dword:00000001\n\
\n\
[Software\\\\Wow6432Node\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{9a6ce18d-11c0-4452-aa35-9f2b8437c686}] 1762\n\
\"BundleCachePath\"=\"C:\\\\ProgramData\\\\Package Cache\\\\{9a6ce18d-11c0-4452-aa35-9f2b8437c686}\\\\VC_redist.x86.exe\"\n\
\"DisplayName\"=\"Microsoft Visual C++ v14 Redistributable (x86) - 14.51.36247\"\n\
\n\
[Software\\\\Wow6432Node\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{0e3bb569-69d6-4c34-bff9-c2f81db5e5f0}] 1762\n\
\"BundleCachePath\"=\"C:\\\\ProgramData\\\\Package Cache\\\\{0e3bb569-69d6-4c34-bff9-c2f81db5e5f0}\\\\VC_redist.x64.exe\"\n\
\"DisplayName\"=\"Microsoft Visual C++ v14 Redistributable (x64) - 14.51.36247\"\n\
\n\
[Software\\\\Wow6432Node\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{11111111-2222-3333-4444-555555555555}] 1762\n\
\"BundleCachePath\"=\"C:\\\\ProgramData\\\\Package Cache\\\\{11111111-2222-3333-4444-555555555555}\\\\a b.exe\"\n\
\"DisplayName\"=\"Microsoft Visual C++ v14 Redistributable (x64) - 14.0\"\n\
\n\
[Software\\\\Wow6432Node\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{4BF7CE18-E151-449F-9190-6CDBED0BB4A2}] 1762\n\
\"DisplayName\"=\"Microsoft Visual C++ 2022 X86 Minimum Runtime - 14.51.36247\"\n\
\"WindowsInstaller\"=dword:00000001\n\
\n\
[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{A26896FB-100F-4934-96F8-C03DBCF401D1\" & calc}] 1\n\
\"DisplayName\"=\"Microsoft Visual C++ 2022 Arm64 Runtime - 14.0\"\n\
\"WindowsInstaller\"=dword:00000001\n\
[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\{22222222-2222-3333-4444-555555555555}] 1\n\
\"DisplayName\"=\"Microsoft Visual C++ 2022 X64 Additional Runtime - 14.51.36247\"\n\
\"WindowsInstaller\"=dword:00000000\n";
        let r = repairs(reg);
        let got: Vec<(&str, &str)> = r
            .iter()
            .map(|x| (x.program.as_str(), x.args[..2].join(" ").leak() as &str))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "C:\\ProgramData\\Package Cache\\{0e3bb569-69d6-4c34-bff9-c2f81db5e5f0}\\VC_redist.x64.exe",
                    "/repair /quiet"
                ),
                (
                    "C:\\ProgramData\\Package Cache\\{9a6ce18d-11c0-4452-aa35-9f2b8437c686}\\VC_redist.x86.exe",
                    "/repair /quiet"
                ),
                (MSIEXEC, "/fp {A26896FB-100F-4934-96F8-C03DBCF401D1}"),
                (MSIEXEC, "/fp {931A2CF0-2404-45EA-82F5-345735AE6A90}"),
            ],
            "x64 bundle first, then the ARM64 runtime; the x86 MSI (Wow6432Node), a cache path with a space, a malformed code and a non-MSI product are left out"
        );
        assert_eq!(
            r[2].name,
            "Microsoft Visual C++ 2022 Arm64 Runtime - 14.51.36247"
        );
        assert_eq!(MSIEXEC, "C:\\windows\\system32\\msiexec.exe");
        assert!(
            r.iter().all(|x| x.program.starts_with("C:\\")),
            "every program a full C:\\ path"
        );
        assert_eq!(repairs(""), vec![]);
        assert_eq!(product_code("{A26896FB-100F-4934-96F8-C03DBCF401D1"), None);
        assert_eq!(product_code("{A26896FB-100F-4934-96F8-C03DBCF401DG}"), None);
        assert_eq!(product_code("{A26896FB-100F-4934-96F8C-03DBCF401D1}"), None);
        assert_eq!(
            bundle_exe(
                "C:\\ProgramData\\Package Cache\\{0e3bb569-69d6-4c34-bff9-c2f81db5e5f0}\\x\\y.exe"
            ),
            None
        );
        assert_eq!(
            bundle_exe(
                "D:\\ProgramData\\Package Cache\\{0e3bb569-69d6-4c34-bff9-c2f81db5e5f0}\\y.exe"
            ),
            None
        );
        assert_eq!(
            bundle_exe(
                "C:\\ProgramData\\Package Cache\\{0e3bb569-69d6-4c34-bff9-c2f81db5e5f0}\\y.msi"
            ),
            None
        );
    }

    /// The failed-repair marker's key moves with any runtime file's size or mtime.
    #[test]
    fn runtime_key_tracks_size_and_mtime() {
        let base = |n: &str| (n == "vcruntime140_1.dll").then_some((100u64, 5i128));
        let k = runtime_key(base);
        assert_eq!(k, runtime_key(base));
        assert!(
            k.starts_with("vcruntime140.dll=-;vcruntime140_1.dll=100@5;"),
            "{k}"
        );
        assert_eq!(k.split(';').count(), RUNTIME.len());
        assert_ne!(
            k,
            runtime_key(|n| (n == "vcruntime140_1.dll").then_some((101, 5)))
        );
        assert_ne!(
            k,
            runtime_key(|n| (n == "vcruntime140_1.dll").then_some((100, 6)))
        );
        assert_ne!(k, runtime_key(|_| Some((100, 5))));
    }
}
