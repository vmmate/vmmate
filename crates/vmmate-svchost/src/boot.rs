// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/wineboot/wineboot.c
//   Copyright (C) 2002 Andreas Mohr
//   Copyright (C) 2002 Shachar Shemesh
//! The per-boot step in Rust: what Wine's `wineboot --init` does on every
//! fresh wineserver of a current prefix, without loading user32/shell32/wininet into the
//! boot process.
//!
//! ntdll runs `C:\windows\system32\wineboot.exe --init` before the first process of a
//! wineserver may run a line of its own code and waits for it (`run_wineboot`). Wine's
//! wineboot spends ~300 ms there under Rosetta, ~140 ms of it loading shell32/user32 only to
//! resolve three folder paths. The `rust` service profiles install this program (the same
//! binary as the service host) as the environment's `wineboot.exe`. For a plain `--init` of
//! an up-to-date prefix it does the boot's work itself:
//! - the version fields of the user shared data page;
//! - the volatile hardware keys (`HKLM\Hardware\Description\System`: SMBIOS strings, one key
//!   per logical processor with its `~MHz`) and the processor environment values;
//! - `HKEY_DYN_DATA`'s two keys, `ActiveComputerName`;
//! - the service host (`services.exe`), waiting for its "started" event as Wine does;
//! - `HKCU\Volatile Environment` (profile, AppData, LocalAppData, user, logon server), which
//!   ntdll copies into every process's environment after boot;
//! - the `\KnownDlls` / `\KnownDlls32` sections (the loader maps known DLLs from them);
//! - wininet's `ProxyEnable` default;
//! - the host's font list (`<prefix>/.vmmate-host-fonts`, written by the controller) in the
//!   volatile value engine patch 0011 replays (`HKCU\Software\Wine\Fonts\HostFonts`), so
//!   no process of the wineserver lists the Mac's fonts through CoreText again;
//! - for a GUI launch (`VMMATE_BOOT_DESKTOP=1`, set by the controller) the desktop process,
//!   started here and waited for (input idle, as win32u waits) before the boot ends, so the
//!   app finds its desktop window ready instead of starting `explorer.exe /desktop` itself
//!   and waiting for it. No race: processes started from Windows do not wait for the boot,
//!   only the first process of the wineserver does, and it cannot ask for a desktop before
//!   the boot event.
//!
//! Everything else goes to Wine's own wineboot, unchanged (`Action::Delegate`): any other
//! command line (`--update`, `--shutdown`, `--end-session`, `--kill`, `--restart`, ...) and
//! any boot with pending work: a prefix update (wine.inf newer than `.update-timestamp`),
//! `wininit.ini` or `PendingFileRenameOperations` renames, `RunServicesOnce` /
//! `RunServices` / `RunOnce` entries, or files in the DLL cache.
//!
//! Not done on purpose (documented differences): the computer name is not re-derived from
//! the Mac's host name on every boot (`SetComputerNameEx` from `gethostname`, which also
//! cost a failing `getaddrinfo` in the sandbox); the prefix keeps the names it was created
//! with. Wine's boot rewrote the same values each time.
//!
//! This module is the platform-independent part (command line, SMBIOS, identifiers, the
//! volatile environment, the update check), tested on the build machine; `bootwin` does the
//! OS calls.

/// What a `wineboot.exe` command line asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `--init` alone (what ntdll's `run_wineboot` passes): the fast boot.
    Init,
    /// Anything else: Wine's builtin wineboot.
    Delegate,
}

/// The arguments of a Windows command line after the program token (`"a b.exe" x` -> `x`).
pub fn args(cmdline: &str) -> &str {
    let s = cmdline.trim_start();
    let rest = if let Some(q) = s.strip_prefix('"') {
        match q.find('"') {
            Some(i) => &q[i + 1..],
            None => "",
        }
    } else {
        match s.find([' ', '\t']) {
            Some(i) => &s[i..],
            None => "",
        }
    };
    rest.trim()
}

/// Whether the program token of a command line names `wineboot.exe` (any directory).
pub fn is_wineboot(cmdline: &str) -> bool {
    let s = cmdline.trim_start();
    let prog = if let Some(q) = s.strip_prefix('"') {
        q.split('"').next().unwrap_or("")
    } else {
        s.split([' ', '\t']).next().unwrap_or("")
    };
    let base = prog.rsplit(['\\', '/']).next().unwrap_or(prog);
    base.eq_ignore_ascii_case("wineboot.exe") || base.eq_ignore_ascii_case("wineboot")
}

pub fn action(cmdline: &str) -> Action {
    let a: Vec<&str> = args(cmdline).split_whitespace().collect();
    match a.as_slice() {
        ["--init"] | ["-i"] => Action::Init,
        _ => Action::Delegate,
    }
}

// ---------- SMBIOS (the firmware table Wine builds from the host) ----------

/// One SMBIOS structure: its type, formatted area (header included) and string set.
#[derive(Debug, Clone, Copy)]
pub struct Entry<'a> {
    pub ty: u8,
    pub formatted: &'a [u8],
    strings: &'a [u8],
}

impl<'a> Entry<'a> {
    pub fn byte(&self, off: usize) -> u8 {
        self.formatted.get(off).copied().unwrap_or(0)
    }
    pub fn word(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.byte(off), self.byte(off + 1)])
    }
    /// String number `id` (1-based) of the structure, as raw bytes (the caller converts with
    /// the ANSI code page, like Wine). 0 or a missing string: None.
    pub fn string(&self, id: u8) -> Option<&'a [u8]> {
        if id == 0 {
            return None;
        }
        self.strings
            .split(|&b| b == 0)
            .take_while(|s| !s.is_empty())
            .nth(id as usize - 1)
    }
}

/// The structures of a raw SMBIOS table as `GetSystemFirmwareTable('RSMB')` returns it
/// (an 8-byte prologue with the table length, then the structures). Stops at the first
/// malformed structure, as Wine's reader does; never reads outside `buf`.
pub fn smbios_entries(buf: &[u8]) -> Vec<Entry<'_>> {
    let mut out = Vec::new();
    if buf.len() < 8 {
        return out;
    }
    let len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    let table = &buf[8..];
    if len < 4 || len > table.len() {
        return out;
    }
    let table = &table[..len];
    let mut at = 0usize;
    while at + 4 <= table.len() && out.len() < 4096 {
        let ty = table[at];
        let flen = table[at + 1] as usize;
        if flen < 4 || at + flen > table.len() {
            break;
        }
        let formatted = &table[at..at + flen];
        // The string set ends with two NULs (one more NUL when it is empty).
        let rest = &table[at + flen..];
        let end = rest.windows(2).position(|w| w == [0, 0]).map(|p| p + 2);
        let Some(end) = end else {
            out.push(Entry {
                ty,
                formatted,
                strings: rest,
            });
            break;
        };
        out.push(Entry {
            ty,
            formatted,
            strings: &rest[..end],
        });
        if ty == 127 {
            break;
        }
        at += flen + end;
    }
    out
}

pub const SMBIOS_BIOS: u8 = 0;
pub const SMBIOS_SYSTEM: u8 = 1;
pub const SMBIOS_BASEBOARD: u8 = 2;
pub const SMBIOS_PROCESSOR: u8 = 4;

/// A registry value to write: a string still in ANSI bytes (SMBIOS strings; the caller
/// converts with the ANSI code page, like Wine) or a DWORD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Val {
    Ansi(Vec<u8>),
    Dword(u32),
}

/// `HKLM\Hardware\Description\System\BIOS`'s values from the SMBIOS table (Wine's set:
/// baseboard, BIOS and system strings, release numbers 0xff when the BIOS structure is too
/// short to carry them). A structure that is missing adds nothing.
pub fn bios_values(entries: &[Entry]) -> Vec<(&'static str, Val)> {
    let first = |ty| entries.iter().find(|e| e.ty == ty);
    let s = |e: &Entry, id: u8| Val::Ansi(e.string(id).unwrap_or_default().to_vec());
    let mut v = Vec::new();
    if let Some(b) = first(SMBIOS_BASEBOARD) {
        v.push(("BaseBoardManufacturer", s(b, b.byte(4))));
        v.push(("BaseBoardProduct", s(b, b.byte(5))));
        v.push(("BaseBoardVersion", s(b, b.byte(6))));
    }
    if let Some(b) = first(SMBIOS_BIOS) {
        v.push(("BIOSVendor", s(b, b.byte(4))));
        v.push(("BIOSVersion", s(b, b.byte(5))));
        v.push(("BIOSReleaseDate", s(b, b.byte(8))));
        let long = b.formatted.len() >= 0x18;
        let n = |off| Val::Dword(if long { b.byte(off) as u32 } else { 0xff });
        v.push(("BiosMajorRelease", n(0x14)));
        v.push(("BiosMinorRelease", n(0x15)));
        v.push(("ECFirmwareMajorVersion", n(0x16)));
        v.push(("ECFirmwareMinorVersion", n(0x17)));
    }
    if let Some(e) = first(SMBIOS_SYSTEM) {
        v.push(("SystemManufacturer", s(e, e.byte(4))));
        v.push(("SystemProductName", s(e, e.byte(5))));
        v.push(("SystemVersion", s(e, e.byte(6))));
        let long = e.formatted.len() >= 0x1b;
        v.push(("SystemSKU", s(e, if long { e.byte(0x19) } else { 0 })));
        v.push(("SystemFamily", s(e, if long { e.byte(0x1a) } else { 0 })));
    }
    v
}

/// One processor package of the SMBIOS table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub vendor: Option<Vec<u8>>,
    pub version: Option<Vec<u8>>,
    pub threads: u32,
}

/// The processor packages, in order, up to the first one too short for SMBIOS 2.5 (Wine's
/// rule: logical processors are numbered across packages by thread count).
pub fn packages(entries: &[Entry]) -> Vec<Package> {
    entries
        .iter()
        .filter(|e| e.ty == SMBIOS_PROCESSOR)
        .take_while(|e| e.formatted.len() >= 0x28)
        .map(|e| Package {
            vendor: e.string(e.byte(7)).map(<[u8]>::to_vec),
            version: e.string(e.byte(0x10)).map(<[u8]>::to_vec),
            threads: if e.formatted.len() >= 0x30 {
                e.word(0x2e) as u32
            } else {
                e.byte(0x25) as u32
            }
            .min(1024),
        })
        .collect()
}

#[cfg(test)]
pub const ARCH_INTEL: u16 = 0;
pub const ARCH_ARM: u16 = 5;
pub const ARCH_AMD64: u16 = 9;
pub const ARCH_ARM64: u16 = 12;

/// `SYSTEM_CPU_INFORMATION`'s part the identifiers use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cpu {
    pub arch: u16,
    pub level: u16,
    pub revision: u16,
    pub features: u32,
}

/// `PROCESSOR_ARCHITECTURE` and the processor identifier (`Identifier` of each processor
/// key, the first half of `PROCESSOR_IDENTIFIER`), as Windows formats them.
pub fn cpu_identifier(cpu: &Cpu, vendor: Option<&str>) -> (&'static str, String) {
    let (hi, lo) = (cpu.revision >> 8, cpu.revision & 0xff);
    match cpu.arch {
        ARCH_ARM => (
            "ARM",
            format!(
                "ARM Family 7 Model {:X} Revision {:X}",
                cpu.level, cpu.revision
            ),
        ),
        ARCH_ARM64 => (
            "ARM64",
            format!(
                "ARMv8 (64-bit) Family 8 Model {:X} Revision {:X}",
                cpu.level, cpu.revision
            ),
        ),
        ARCH_AMD64 => (
            "AMD64",
            format!(
                "{} Family {} Model {hi} Stepping {lo}",
                if vendor == Some("AuthenticAMD") {
                    "AMD64"
                } else {
                    "Intel64"
                },
                cpu.level
            ),
        ),
        _ => (
            "x86",
            format!("x86 Family {} Model {hi} Stepping {lo}", cpu.level),
        ),
    }
}

/// Whether the processor keys get a `FloatingPointProcessor` sibling (x86 family only).
pub fn has_fpu_key(cpu: &Cpu) -> bool {
    !matches!(cpu.arch, ARCH_ARM | ARCH_ARM64)
}

/// `Session Manager\Environment`'s processor values (written for the first package).
pub fn processor_env(
    cpu: &Cpu,
    arch: &str,
    id: &str,
    vendor: Option<&str>,
    count: u32,
) -> [(&'static str, String); 5] {
    [
        ("PROCESSOR_ARCHITECTURE", arch.to_string()),
        (
            "PROCESSOR_IDENTIFIER",
            format!("{id}, {}", vendor.unwrap_or("Unknown")),
        ),
        ("PROCESSOR_LEVEL", cpu.level.to_string()),
        ("PROCESSOR_REVISION", format!("{:04x}", cpu.revision)),
        ("NUMBER_OF_PROCESSORS", count.to_string()),
    ]
}

/// `~MHz` from a TSC frequency in Hz, rounded to the nearest MHz (Wine truncates its
/// calibrated value, so it alternates between 999 and 1000 under Rosetta's 1 GHz counter).
pub fn mhz(tsc_hz: u64) -> u32 {
    ((tsc_hz + 500_000) / 1_000_000).min(u32::MAX as u64) as u32
}

// ---------- the user's volatile environment ----------

/// Replace `%USERPROFILE%` (any case) with `profile`, as shell32 does before expanding the
/// rest of a `User Shell Folders` value with the process environment (at boot the process
/// has no USERPROFILE yet).
pub fn with_profile(value: &str, profile: &str) -> String {
    const VAR: &str = "%USERPROFILE%";
    let mut out = String::with_capacity(value.len() + profile.len());
    let mut rest = value;
    while let Some(i) = rest
        .char_indices()
        .map(|(i, _)| i)
        .find(|&i| rest[i..].len() >= VAR.len() && rest[i..i + VAR.len()].eq_ignore_ascii_case(VAR))
    {
        out.push_str(&rest[..i]);
        out.push_str(profile);
        rest = &rest[i + VAR.len()..];
    }
    out.push_str(rest);
    out
}

/// What `HKCU\Volatile Environment` gets (Wine's wineboot set, in its order): every input
/// that could not be resolved is left out, as Wine leaves out a failed lookup.
pub struct Volatile<'a> {
    pub appdata: Option<&'a str>,
    pub profile: Option<&'a str>,
    pub user: Option<&'a str>,
    pub local_appdata: Option<&'a str>,
    pub computer: Option<&'a str>,
}

pub fn volatile_env(v: &Volatile) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(a) = v.appdata {
        out.push(("APPDATA", a.to_string()));
    }
    out.push(("CLIENTNAME", "Console".to_string()));
    if let Some(p) = v.profile {
        out.push(("USERPROFILE", p.to_string()));
        // "C:\users\x" -> HOMEPATH "\users\x", HOMEDRIVE "C:".
        let split = p.char_indices().nth(2).map_or(p.len(), |(i, _)| i);
        out.push(("HOMEPATH", p[split..].to_string()));
        out.push(("HOMEDRIVE", p[..split].to_string()));
    }
    if let Some(u) = v.user {
        out.push(("USERNAME", u.to_string()));
    }
    out.push(("HOMESHARE", String::new()));
    if let Some(l) = v.local_appdata {
        out.push(("LOCALAPPDATA", l.to_string()));
    }
    if let Some(c) = v.computer {
        out.push(("USERDOMAIN", c.to_string()));
        out.push(("LOGONSERVER", format!("\\\\{c}")));
    }
    out.push(("SESSIONNAME", "Console".to_string()));
    out
}

/// The user name a profile directory was created for: its last component, when it sits
/// directly in the profiles directory (`C:\users\vmmate` in `C:\users`; `crossover` in prefixes made
/// before the vmmate engine's profile rename). Wine names the profile after `GetUserNameW` when it
/// creates the prefix.
pub fn user_from_profile<'a>(profile: &'a str, profiles_dir: Option<&str>) -> Option<&'a str> {
    let dir = profiles_dir?.trim_end_matches('\\');
    let (parent, name) = profile.trim_end_matches('\\').rsplit_once('\\')?;
    (parent.eq_ignore_ascii_case(dir) && !name.is_empty()).then_some(name)
}

/// A SID in its string form (`S-1-5-21-0-0-0-1000`) from its binary form.
pub fn sid_string(sid: &[u8]) -> Option<String> {
    let (&rev, rest) = sid.split_first()?;
    let (&n, rest) = rest.split_first()?;
    let auth = rest.get(..6)?;
    let subs = rest.get(6..6 + 4 * n as usize)?;
    let mut s = if auth[0] == 0 && auth[1] == 0 {
        format!(
            "S-{rev}-{}",
            u32::from_be_bytes([auth[2], auth[3], auth[4], auth[5]])
        )
    } else {
        let v = auth.iter().fold(0u64, |a, &b| (a << 8) | b as u64);
        format!("S-{rev}-0x{v:012X}")
    };
    for c in subs.as_chunks::<4>().0 {
        s.push_str(&format!("-{}", u32::from_le_bytes(*c)));
    }
    Some(s)
}

/// An environment block for a child of the boot: the boot's own variables without
/// `WINEBOOTSTRAPMODE` (which makes ntdll fake builtin files in the child), with `extra`
/// set the way ntdll sets the volatile environment in later processes (replacing a
/// variable of the same name, any case). Returns `name=value` entries.
pub fn child_env(own: &[(String, String)], extra: &[(&str, String)]) -> Vec<String> {
    let mut out: Vec<(String, String)> = own
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("WINEBOOTSTRAPMODE"))
        .filter(|(k, _)| !extra.iter().any(|(e, _)| e.eq_ignore_ascii_case(k)))
        .cloned()
        .collect();
    out.extend(extra.iter().map(|(k, v)| (k.to_string(), v.clone())));
    out.sort_by_key(|(k, _)| k.to_ascii_uppercase());
    out.into_iter().map(|(k, v)| format!("{k}={v}")).collect()
}

// ---------- the update check ----------

/// Whether wineboot would update the prefix: `.update-timestamp` missing, or holding
/// another number than wine.inf's mtime (seconds), unless it starts with "disable".
pub fn needs_update(stamp: Option<&[u8]>, inf_mtime: u64) -> bool {
    let Some(b) = stamp else { return true };
    if b.starts_with(b"disable") {
        return false;
    }
    let digits: Vec<u8> = b
        .iter()
        .copied()
        .skip_while(|c| c.is_ascii_whitespace())
        .take_while(u8::is_ascii_digit)
        .collect();
    let v = std::str::from_utf8(&digits)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    v != inf_mtime
}

/// A Wine NT path (`\??\unix\...`, `\??\Z:\...`) as a Win32 path (`\\?\...`).
pub fn win32_path(nt: &str) -> String {
    match nt.strip_prefix("\\??\\") {
        Some(rest) => format!("\\\\?\\{rest}"),
        None => nt.to_string(),
    }
}

// ---------- the host's fonts ----------

/// The host font list the controller puts in the prefix (`.vmmate-host-fonts`), in engine
/// patch 0011's format: at most 512 KB of NUL-terminated absolute POSIX paths.
pub fn host_font_list_valid(list: &[u8]) -> bool {
    !list.is_empty()
        && list.len() <= 512 * 1024
        && list.last() == Some(&0)
        && list[..list.len() - 1]
            .split(|&b| b == 0)
            .all(|p| p.first() == Some(&b'/'))
}

// ---------- known DLLs ----------

/// The known-DLL list: names compared without case, each at most 63 characters (Wine's
/// buffer), in first-seen order; returns whether `name` was added.
pub fn add_known(list: &mut Vec<String>, name: &str) -> bool {
    if name.is_empty() || name.chars().count() >= 64 || list.len() >= 4096 {
        return false;
    }
    if list.iter().any(|n| n.eq_ignore_ascii_case(name)) {
        return false;
    }
    list.push(name.to_string());
    true
}

/// Largest DLL whose import names the boot reads (larger files: no imports followed).
pub const IMPORT_FILE_CAP: u64 = 256 << 20;
/// Bytes of a DLL read for its headers.
const IMPORT_HEADER_READ: u64 = 64 << 10;

/// The import names of a DLL file, read with `read_at(offset, buf)` (which fills `buf` from
/// `offset`, false on any failure or short read) from a file of `len` bytes. For `\KnownDlls`
/// (the boot follows each native known DLL's imports): mapping the image section to read them
/// cost 4-7 ms per DLL on the native engine, 250-440 ms of every boot.
///
/// The file is guest-writable (system32 of an environment): its bytes are untrusted. Only the
/// headers and the sections the import table and its names lie in are read, into a buffer the
/// size of the file (zero elsewhere); every table is parsed by vmmate-peimage with bounds (RVAs
/// through the sections' raw extents, names at most `MAX_NAME` bytes and NUL-terminated, at
/// most `MAX_DESCRIPTORS` descriptors). Any error (a read, a malformed header or table, a name
/// that is not UTF-8) gives `None`: the DLL's imports are not followed. That is stricter than
/// the image view's walk, which kept the names read before an error; the DLL's own section is
/// created (or refused) by the caller as before.
pub fn file_import_names(
    len: u64,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> bool,
) -> Option<Vec<String>> {
    use vmmate_peimage::Pe;
    use vmmate_peimage::image::dir;
    use vmmate_peimage::imports::Imports;
    if !(64..=IMPORT_FILE_CAP).contains(&len) {
        return None;
    }
    let mut data = vec![0u8; usize::try_from(len).ok()?];
    let head = len.min(IMPORT_HEADER_READ) as usize;
    if !read_at(0, &mut data[..head]) {
        return None;
    }
    // Every header byte the parse reads (up to the end of the section table, and
    // SizeOfHeaders) must come from that first read.
    let u16_at = |o: usize| Some(u16::from_le_bytes(data.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(data.get(o..o + 4)?.try_into().ok()?));
    let lfanew = u32_at(0x3c)? as usize;
    let n_sections = u16_at(lfanew.checked_add(6)?)? as usize;
    let opt_size = u16_at(lfanew.checked_add(20)?)? as usize;
    let table_end = lfanew
        .checked_add(24)?
        .checked_add(opt_size)?
        .checked_add(n_sections.checked_mul(40)?)?;
    let mut loaded = {
        let pe = Pe::parse(&data).ok()?;
        if table_end > head || pe.size_of_headers as usize > head {
            return None;
        }
        vec![false; pe.sections().len()]
    };
    // Each pass reads the sections the last walk needed and did not have yet; a section is
    // read at most once, so this ends after at most one pass per section, plus one.
    for _ in 0..=loaded.len() {
        let reads: Vec<(usize, usize, usize)> = {
            let pe = Pe::parse(&data).ok()?;
            let Some(d) = pe.dir(dir::IMPORT) else {
                return Some(Vec::new());
            };
            // the section a byte at `rva` lies in, and the section a file offset lies in
            let by_rva = |rva: u64| {
                pe.sections().iter().position(|s| {
                    let va = s.virtual_address as u64;
                    rva >= va && rva < va + s.mapped_size() as u64
                })
            };
            let by_off = |off: usize| {
                pe.sections().iter().position(|s| {
                    let (ptr, avail) = pe.raw_extent(s);
                    off >= ptr && off - ptr < avail
                })
            };
            let mut need: Vec<usize> = Vec::new();
            let want = |i: Option<usize>, need: &mut Vec<usize>| {
                if let Some(i) = i
                    && !loaded[i]
                    && !need.contains(&i)
                {
                    need.push(i);
                }
            };
            let mut names = Vec::new();
            let mut failed = false;
            for r in Imports::new(&pe) {
                match r {
                    Ok(imp) => {
                        // the name's bytes: from a section read already (zeros otherwise)
                        let off = imp.dll.as_ptr() as usize - data.as_ptr() as usize;
                        want(by_off(off), &mut need);
                        match std::str::from_utf8(imp.dll) {
                            Ok(s) => names.push(s.to_string()),
                            Err(_) => failed = true,
                        }
                    }
                    Err(_) => failed = true,
                }
                if failed {
                    break;
                }
            }
            // the descriptors walked, the terminating one included (an unread section reads as
            // zeros, which ends the table early: its section is read and the table walked again)
            for i in 0..=names.len() as u64 {
                let at = d.rva as u64 + i * 20;
                want(by_rva(at), &mut need);
                want(by_rva(at + 19), &mut need);
            }
            if need.is_empty() {
                return (!failed).then_some(names);
            }
            need.iter()
                .map(|&i| {
                    let (ptr, avail) = pe.raw_extent(&pe.sections()[i]);
                    (i, ptr, avail)
                })
                .collect()
        };
        for (i, ptr, avail) in reads {
            let end = ptr.checked_add(avail)?;
            if avail > 0 && !read_at(ptr as u64, data.get_mut(ptr..end)?) {
                return None;
            }
            loaded[i] = true;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines() {
        assert_eq!(
            action("\"C:\\windows\\system32\\wineboot.exe\" --init"),
            Action::Init
        );
        assert_eq!(action("wineboot.exe -i"), Action::Init);
        assert_eq!(action("wineboot --init "), Action::Init);
        for other in [
            "wineboot.exe",
            "wineboot.exe --init --update",
            "wineboot.exe -u",
            "wineboot.exe -if",
            "wineboot.exe --end-session --shutdown",
            "\"C:\\windows\\system32\\wineboot.exe\" -k",
            "\"C:\\a b\\wineboot.exe",
        ] {
            assert_eq!(action(other), Action::Delegate, "{other:?}");
        }
        assert!(is_wineboot(
            "\"C:\\windows\\system32\\wineboot.exe\" --init"
        ));
        assert!(is_wineboot("C:\\windows\\system32\\WINEBOOT.EXE"));
        assert!(is_wineboot("wineboot -u"));
        assert!(!is_wineboot("\"C:\\windows\\system32\\services.exe\""));
        assert!(!is_wineboot("services.exe wineboot.exe"));
        assert!(!is_wineboot(""));
    }

    /// A table like Wine's on a Mac (prologue + BIOS, system, baseboard, two processors,
    /// end), structures built field by field.
    fn table(proc_len: usize) -> Vec<u8> {
        let mut t = Vec::new();
        let mut put = |ty: u8, formatted: Vec<u8>, strings: &[&str]| {
            let mut f = formatted;
            f[0] = ty;
            f[1] = f.len() as u8;
            t.extend_from_slice(&f);
            if strings.is_empty() {
                t.extend_from_slice(&[0, 0]);
            } else {
                for s in strings {
                    t.extend_from_slice(s.as_bytes());
                    t.push(0);
                }
                t.push(0);
            }
        };
        let mut bios = vec![0u8; 0x18];
        (bios[4], bios[5], bios[8]) = (1, 2, 3);
        (bios[0x14], bios[0x15], bios[0x16], bios[0x17]) = (2, 3, 4, 5);
        put(0, bios, &["Apple Inc.", "1.0", "01/01/2021"]);
        let mut sys = vec![0u8; 0x1b];
        (sys[4], sys[5], sys[6], sys[0x19], sys[0x1a]) = (1, 2, 3, 0, 2);
        put(1, sys, &["Apple Inc.", "Mac14,15", "1.0"]);
        let mut bb = vec![0u8; 8];
        (bb[4], bb[5], bb[6]) = (1, 2, 2);
        put(2, bb, &["Apple Inc.", "Mac14,15"]);
        for _ in 0..2 {
            let mut p = vec![0u8; proc_len];
            (p[7], p[0x10]) = (1, 2);
            if proc_len > 0x25 {
                p[0x25] = 3;
            }
            if proc_len >= 0x30 {
                p[0x2e] = 4;
            }
            put(4, p, &["GenuineIntel", "VirtualApple @ 2.50GHz"]);
        }
        put(127, vec![0u8; 4], &[]);
        let mut out = vec![0, 3, 4, 0];
        out.extend_from_slice(&(t.len() as u32).to_le_bytes());
        out.extend_from_slice(&t);
        out
    }

    #[test]
    fn smbios_values_match_wines() {
        let t = table(0x30);
        let e = smbios_entries(&t);
        assert_eq!(e.len(), 6);
        let v = bios_values(&e);
        let get = |n: &str| v.iter().find(|(k, _)| *k == n).map(|(_, v)| v.clone());
        let a = |s: &str| Some(Val::Ansi(s.as_bytes().to_vec()));
        assert_eq!(get("BaseBoardManufacturer"), a("Apple Inc."));
        assert_eq!(get("BaseBoardVersion"), a("Mac14,15"));
        assert_eq!(get("BIOSReleaseDate"), a("01/01/2021"));
        assert_eq!(get("BiosMajorRelease"), Some(Val::Dword(2)));
        assert_eq!(get("ECFirmwareMinorVersion"), Some(Val::Dword(5)));
        assert_eq!(get("SystemProductName"), a("Mac14,15"));
        assert_eq!(get("SystemSKU"), a(""));
        assert_eq!(get("SystemFamily"), a("Mac14,15"));
        assert_eq!(v.len(), 3 + 7 + 5);
        let p = packages(&e);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].threads, 4);
        assert_eq!(p[0].vendor.as_deref(), Some(&b"GenuineIntel"[..]));
        assert_eq!(
            p[1].version.as_deref(),
            Some(&b"VirtualApple @ 2.50GHz"[..])
        );
        // SMBIOS 2.5 processors (no 2-byte thread count): the 1-byte count.
        assert_eq!(packages(&smbios_entries(&table(0x28)))[0].threads, 3);
        // Older ones are not processors Wine lists.
        assert!(packages(&smbios_entries(&table(0x20))).is_empty());
    }

    #[test]
    fn short_bios_gets_ff_releases() {
        let mut t = Vec::new();
        let mut bios = vec![0u8; 0x12];
        bios[1] = 0x12;
        (bios[4], bios[5], bios[8]) = (1, 0, 9);
        t.extend_from_slice(&bios);
        t.extend_from_slice(b"V\0\0");
        let mut buf = vec![0, 3, 4, 0];
        buf.extend_from_slice(&(t.len() as u32).to_le_bytes());
        buf.extend_from_slice(&t);
        let v = bios_values(&smbios_entries(&buf));
        assert!(v.contains(&("BiosMajorRelease", Val::Dword(0xff))));
        assert!(v.contains(&("BIOSVendor", Val::Ansi(b"V".to_vec()))));
        assert!(v.contains(&("BIOSVersion", Val::Ansi(vec![]))));
        assert!(v.contains(&("BIOSReleaseDate", Val::Ansi(vec![]))));
    }

    #[test]
    fn hostile_tables_stay_in_bounds() {
        assert!(smbios_entries(&[]).is_empty());
        assert!(smbios_entries(&[0, 3, 4, 0, 0xff, 0xff, 0, 0]).is_empty());
        // Structure claiming more than the table.
        let mut b = vec![0, 3, 4, 0, 8, 0, 0, 0];
        b.extend_from_slice(&[4, 0x40, 0, 0, 1, 2, 3, 4]);
        assert!(smbios_entries(&b).is_empty());
        // Zero-length header stops the walk.
        let mut b = vec![0, 3, 4, 0, 8, 0, 0, 0];
        b.extend_from_slice(&[4, 0, 0, 0, 0, 0, 0, 0]);
        assert!(smbios_entries(&b).is_empty());
        // Unterminated strings: kept, walk ends; string lookups stay inside.
        let mut b = vec![0, 3, 4, 0, 10, 0, 0, 0];
        b.extend_from_slice(&[1, 4, 0, 0, b'a', 0, b'b', b'c', b'd', b'e']);
        let e = smbios_entries(&b);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].string(1), Some(&b"a"[..]));
        assert_eq!(e[0].string(2), Some(&b"bcde"[..]));
        assert_eq!(e[0].string(3), None);
        assert_eq!(e[0].byte(200), 0);
        // Random bytes never panic.
        let mut x = 0x1234_5678u32;
        for n in 0..2000 {
            let len = (n % 300) as usize;
            let mut b = vec![0, 3, 4, 0];
            b.extend_from_slice(&(len as u32).to_le_bytes());
            for _ in 0..len {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                b.push(x as u8);
            }
            let e = smbios_entries(&b);
            let _ = bios_values(&e);
            let _ = packages(&e);
        }
    }

    #[test]
    fn identifiers_like_windows() {
        let cpu = Cpu {
            arch: ARCH_AMD64,
            level: 6,
            revision: 0x2c00,
            features: 0,
        };
        let (arch, id) = cpu_identifier(&cpu, Some("GenuineIntel"));
        assert_eq!(
            (arch, id.as_str()),
            ("AMD64", "Intel64 Family 6 Model 44 Stepping 0")
        );
        assert_eq!(
            cpu_identifier(&cpu, Some("AuthenticAMD")).1,
            "AMD64 Family 6 Model 44 Stepping 0"
        );
        let env = processor_env(&cpu, arch, &id, Some("GenuineIntel"), 8);
        assert_eq!(
            env[1].1,
            "Intel64 Family 6 Model 44 Stepping 0, GenuineIntel"
        );
        assert_eq!(env[3].1, "2c00");
        assert_eq!(env[4].1, "8");
        assert_eq!(
            processor_env(&cpu, arch, &id, None, 1)[1].1,
            format!("{id}, Unknown")
        );
        let arm = Cpu {
            arch: ARCH_ARM64,
            level: 0xd,
            revision: 0x4b,
            features: 0,
        };
        assert_eq!(
            cpu_identifier(&arm, None),
            (
                "ARM64",
                "ARMv8 (64-bit) Family 8 Model D Revision 4B".into()
            )
        );
        assert!(!has_fpu_key(&arm) && has_fpu_key(&cpu));
        let x86 = Cpu {
            arch: ARCH_INTEL,
            ..cpu
        };
        assert_eq!(
            cpu_identifier(&x86, None).1,
            "x86 Family 6 Model 44 Stepping 0"
        );
        assert_eq!(mhz(999_972_424), 1000);
        assert_eq!(mhz(2_400_400_000), 2400);
        assert_eq!(mhz(0), 0);
    }

    #[test]
    fn volatile_environment_like_wineboot() {
        assert_eq!(
            with_profile("%USERPROFILE%\\AppData\\Roaming", "C:\\users\\vmmate"),
            "C:\\users\\vmmate\\AppData\\Roaming"
        );
        assert_eq!(with_profile("%userprofile%\\x%USERPROFILE%", "P"), "P\\xP");
        assert_eq!(with_profile("C:\\x", "P"), "C:\\x");
        let v = volatile_env(&Volatile {
            appdata: Some("C:\\users\\vmmate\\AppData\\Roaming"),
            profile: Some("C:\\users\\vmmate"),
            user: Some("vmmate"),
            local_appdata: Some("C:\\users\\vmmate\\AppData\\Local"),
            computer: Some("MACBOOK-AIR"),
        });
        let get = |n: &str| v.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_str());
        assert_eq!(get("HOMEDRIVE"), Some("C:"));
        assert_eq!(get("HOMEPATH"), Some("\\users\\vmmate"));
        assert_eq!(get("LOGONSERVER"), Some("\\\\MACBOOK-AIR"));
        assert_eq!(get("USERDOMAIN"), Some("MACBOOK-AIR"));
        assert_eq!(get("HOMESHARE"), Some(""));
        assert_eq!(get("SESSIONNAME"), Some("Console"));
        assert_eq!(v.len(), 11);
        let none = volatile_env(&Volatile {
            appdata: None,
            profile: None,
            user: None,
            local_appdata: None,
            computer: None,
        });
        assert_eq!(
            none.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
            ["CLIENTNAME", "HOMESHARE", "SESSIONNAME"]
        );
    }

    #[test]
    fn user_of_a_profile() {
        assert_eq!(
            user_from_profile("C:\\users\\vmmate", Some("C:\\users")),
            Some("vmmate")
        );
        assert_eq!(
            user_from_profile("C:\\users\\crossover", Some("C:\\users")),
            Some("crossover")
        );
        assert_eq!(
            user_from_profile("C:\\Users\\anna\\", Some("c:\\users\\")),
            Some("anna")
        );
        assert_eq!(user_from_profile("D:\\home\\x", Some("C:\\users")), None);
        assert_eq!(
            user_from_profile("C:\\users\\a\\b", Some("C:\\users")),
            None
        );
        assert_eq!(user_from_profile("C:\\users\\x", None), None);
        assert_eq!(user_from_profile("x", Some("C:\\users")), None);
    }

    #[test]
    fn sids() {
        let mut b = vec![1, 5, 0, 0, 0, 0, 0, 5];
        for v in [21u32, 0, 0, 0, 1000] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(sid_string(&b).as_deref(), Some("S-1-5-21-0-0-0-1000"));
        assert_eq!(sid_string(&b[..10]), None);
        assert_eq!(
            sid_string(&[1, 0, 1, 0, 0, 0, 0, 0]).as_deref(),
            Some("S-1-0x010000000000")
        );
    }

    #[test]
    fn child_environment() {
        let own = vec![
            ("PATH".to_string(), "C:\\windows".to_string()),
            ("WINEBOOTSTRAPMODE".to_string(), "1".to_string()),
            ("UserProfile".to_string(), "old".to_string()),
        ];
        let e = child_env(&own, &[("USERPROFILE", "C:\\users\\x".to_string())]);
        assert_eq!(e, ["PATH=C:\\windows", "USERPROFILE=C:\\users\\x"]);
    }

    #[test]
    fn update_check() {
        assert!(needs_update(None, 5));
        assert!(!needs_update(Some(b"1791879818\n"), 1791879818));
        assert!(needs_update(Some(b"1791879818\n"), 1791879819));
        assert!(!needs_update(Some(b"disable\n"), 7));
        assert!(needs_update(Some(b""), 7));
        assert!(needs_update(Some(b"garbage"), 7));
        assert_eq!(
            win32_path("\\??\\unix\\Users\\x\\.update-timestamp"),
            "\\\\?\\unix\\Users\\x\\.update-timestamp"
        );
        assert_eq!(win32_path("C:\\x"), "C:\\x");
    }

    #[test]
    fn host_font_lists() {
        assert!(host_font_list_valid(
            b"/System/Library/Fonts/a.ttc\0/b c.otf\0"
        ));
        for bad in [&b""[..], b"/a", b"a\0", b"/a\0\0", b"\0"] {
            assert!(!host_font_list_valid(bad), "{bad:?}");
        }
        let mut big = vec![b'/'; 512 * 1024];
        *big.last_mut().unwrap() = 0;
        assert!(host_font_list_valid(&big));
        big.insert(0, b'/');
        assert!(!host_font_list_valid(&big));
    }

    #[test]
    fn known_dll_list() {
        let mut l = Vec::new();
        assert!(add_known(&mut l, "kernel32.dll"));
        assert!(!add_known(&mut l, "KERNEL32.DLL"));
        assert!(!add_known(&mut l, ""));
        assert!(!add_known(&mut l, &"a".repeat(64)));
        assert!(add_known(&mut l, &"a".repeat(63)));
        assert_eq!(l.len(), 2);
    }

    // ---- file_import_names: a minimal PE32+ DLL built here ----

    fn put16(b: &mut [u8], o: usize, v: u16) {
        b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Offset of the optional header and of section `i`'s table entry.
    const OPT: usize = 0x44 + 20;
    fn sec(i: usize) -> usize {
        OPT + 0xf0 + i * 40
    }

    /// A DLL with sections at 0x1000 (raw at 0x400) and, when `names_apart`, at 0x2000 (raw
    /// at 0x400 + `raw`): the import descriptors in the first, the names in the first or the
    /// second. `raw` is each section's raw size (at most 0x1000, the virtual size).
    fn dll(names: &[&str], names_apart: bool, raw: usize) -> Vec<u8> {
        let nsec = if names_apart { 2 } else { 1 };
        let mut b = vec![0u8; 0x400 + raw * nsec];
        b[0] = b'M';
        b[1] = b'Z';
        put32(&mut b, 0x3c, 0x40);
        b[0x40..0x44].copy_from_slice(b"PE\0\0");
        put16(&mut b, 0x44, 0xaa64);
        put16(&mut b, 0x44 + 2, nsec as u16);
        put16(&mut b, 0x44 + 16, 0xf0);
        put16(&mut b, 0x44 + 18, 0x2022);
        put16(&mut b, OPT, 0x20b);
        b[OPT + 24..OPT + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
        put32(&mut b, OPT + 32, 0x1000);
        put32(&mut b, OPT + 36, 0x200);
        put32(&mut b, OPT + 56, 0x1000 + 0x1000 * nsec as u32);
        put32(&mut b, OPT + 60, 0x400);
        put32(&mut b, OPT + 108, 16);
        put32(&mut b, OPT + 112 + 8, 0x1000); // the import directory
        put32(&mut b, OPT + 112 + 12, 20 * (names.len() as u32 + 1));
        for i in 0..nsec {
            let s = sec(i);
            b[s..s + 6].copy_from_slice(if i == 0 { b".idata" } else { b".names" });
            put32(&mut b, s + 8, 0x1000);
            put32(&mut b, s + 12, 0x1000 * (i as u32 + 1));
            put32(&mut b, s + 16, raw as u32);
            put32(&mut b, s + 20, 0x400 + (raw * i) as u32);
            put32(&mut b, s + 36, 0x4000_0040);
        }
        let (mut name_rva, mut name_off) = if names_apart {
            (0x2000u32, 0x400 + raw)
        } else {
            let at = 20 * (names.len() + 1) + 8;
            (0x1000 + at as u32, 0x400 + at)
        };
        let thunk_rva = 0x1000 + 20 * (names.len() as u32 + 1);
        for (i, n) in names.iter().enumerate() {
            let d = 0x400 + i * 20;
            put32(&mut b, d + 12, name_rva);
            put32(&mut b, d + 16, thunk_rva);
            b[name_off..name_off + n.len()].copy_from_slice(n.as_bytes());
            name_rva += n.len() as u32 + 1;
            name_off += n.len() + 1;
        }
        b
    }

    fn names_of(file: &[u8]) -> Option<Vec<String>> {
        file_import_names(file.len() as u64, &mut |off, buf| {
            let Some(src) = usize::try_from(off)
                .ok()
                .and_then(|o| file.get(o..o.checked_add(buf.len())?))
            else {
                return false;
            };
            buf.copy_from_slice(src);
            true
        })
    }

    /// The whole file parsed at once, strictly (any error: None).
    fn reference(file: &[u8]) -> Option<Vec<String>> {
        let pe = vmmate_peimage::Pe::parse(file).ok()?;
        let mut v = Vec::new();
        for d in vmmate_peimage::imports::Imports::new(&pe) {
            v.push(std::str::from_utf8(d.ok()?.dll).ok()?.to_string());
        }
        Some(v)
    }

    #[test]
    fn import_names_of_a_dll_file() {
        let want = vec!["kernel32.dll".to_string(), "ntdll.dll".to_string()];
        for apart in [false, true] {
            let f = dll(&["kernel32.dll", "ntdll.dll"], apart, 0x200);
            assert_eq!(names_of(&f), Some(want.clone()), "apart {apart}");
            assert_eq!(reference(&f), Some(want.clone()));
        }
        assert_eq!(names_of(&dll(&[], false, 0x200)), Some(vec![]));
    }

    #[test]
    fn import_names_refuse_malformed_files() {
        let good = dll(&["kernel32.dll"], true, 0x200);
        // truncated headers, and a file cut inside its section table
        assert_eq!(names_of(&good[..40]), None);
        assert_eq!(names_of(&good[..sec(1) + 10]), None);
        // a name RVA past the section's raw data (inside its virtual size)
        let mut f = good.clone();
        put32(&mut f, 0x400 + 12, 0x2000 + 0x300);
        assert_eq!(names_of(&f), None);
        // a name RVA past SizeOfImage
        put32(&mut f, 0x400 + 12, 0x9000);
        assert_eq!(names_of(&f), None);
        // a name with no NUL before the end of its section's raw data
        let mut f = good.clone();
        for b in &mut f[0x600..0x800] {
            *b = b'a';
        }
        assert_eq!(names_of(&f), None);
        // a name longer than MAX_NAME (its NUL far away)
        let mut f = dll(&["kernel32.dll"], true, 0x1000);
        for b in &mut f[0x1400..0x1400 + 0x900] {
            *b = b'b';
        }
        assert_eq!(names_of(&f), None);
        // a name that is not UTF-8
        let mut f = good.clone();
        f[0x600] = 0xff;
        assert_eq!(names_of(&f), None);
        // a failed read
        assert_eq!(
            file_import_names(good.len() as u64, &mut |_, _| false),
            None
        );
        // sizes out of range
        assert_eq!(file_import_names(10, &mut |_, _| true), None);
        assert_eq!(
            file_import_names(IMPORT_FILE_CAP + 1, &mut |_, _| true),
            None
        );
    }

    #[test]
    fn import_names_stop_at_the_descriptor_cap() {
        // an endless descriptor list: every slot of a 128 KiB section is a descriptor naming
        // one name; the walk stops at MAX_DESCRIPTORS with an error: nothing is followed
        let raw = 0x20000usize;
        let mut f = vec![0u8; 0x400 + raw];
        f[..0x400].copy_from_slice(&dll(&[], false, 0x200)[..0x400]);
        put32(&mut f, sec(0) + 8, raw as u32);
        put32(&mut f, sec(0) + 16, raw as u32);
        put32(&mut f, OPT + 56, 0x1000 + raw as u32);
        put32(&mut f, OPT + 112 + 12, raw as u32);
        let name_at = raw - 0x10;
        f[0x400 + name_at..0x400 + name_at + 5].copy_from_slice(b"x.dll");
        let mut i = 0;
        while (i + 1) * 20 <= name_at {
            put32(&mut f, 0x400 + i * 20 + 12, 0x1000 + name_at as u32);
            put32(&mut f, 0x400 + i * 20 + 16, 0x1000);
            i += 1;
        }
        assert!(i > vmmate_peimage::imports::MAX_DESCRIPTORS);
        assert_eq!(names_of(&f), None);
    }

    #[test]
    fn import_names_fuzz_matches_the_whole_file_parse() {
        // mutated files: never a panic, and what is accepted is exactly what a strict parse
        // of the whole file gives (reading only some sections changes nothing accepted)
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let bases = [
            dll(&["kernel32.dll", "ntdll.dll", "user32.dll"], false, 0x200),
            dll(&["kernel32.dll", "ntdll.dll", "user32.dll"], true, 0x200),
        ];
        let mut accepted = 0;
        for i in 0..20_000 {
            let mut f = bases[i % 2].clone();
            for _ in 0..1 + next() % 4 {
                let at = (next() % f.len() as u64) as usize;
                f[at] = match next() % 4 {
                    0 => 0,
                    1 => 0xff,
                    _ => next() as u8,
                };
            }
            if next() % 16 == 0 {
                let cut = (next() % f.len() as u64) as usize;
                f.truncate(cut);
            }
            let got = names_of(&f);
            if got.is_some() {
                accepted += 1;
                assert_eq!(got, reference(&f), "case {i}");
            }
        }
        assert!(accepted > 1000, "{accepted}");
    }
}
