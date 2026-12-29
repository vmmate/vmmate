//! Which host an Omaha offline installer needs (docs/designs/omaha-host-arch.md).
//!
//! Google's enterprise MSI for Chrome (`googlechromestandaloneenterprise64.msi`) runs the Chromium
//! updater's 32-bit x86 metainstaller with an offline manifest: an Omaha 3.0 `<response>` whose
//! `<systemrequirements platform="win" arch="x64" .../>` names the hosts its payload installs on.
//! The updater decides in `IsOsSupported` (chrome/updater/win/manifest_util.cc,
//! app_install_win.cc `DoInstallAppOffline`): its own architecture is `arm64` on an ARM64 native
//! machine (`update_client::GetArchitecture`, from `IsWow64Process2`), and `x64` then needs
//! `kernel32!IsWow64GuestMachineSupported(IMAGE_FILE_MACHINE_AMD64)`. Wine exports no such function
//! (only ntdll's `RtlWow64IsWowGuestMachineSupported`, which lists the WoW64 guests i386 and ARM), so
//! the answer falls back to "x86 only": the updater reports "OS not supported" with error code 0,
//! its exit code is that 0, and the MSI's `DoInstall` action succeeds with no Chrome installed.
//! On an x64 host (WineHQ on x86_64) the architectures match and Chrome installs.
//!
//! This crate reads the manifest out of the package and says when the install needs an x64 host:
//! with `VMMATE_OMAHA_HOST_X64` on in the controller's environment (the default,
//! docs/designs/ch3-browsers-default.md; `=0` is the kill switch), the controller then runs the
//! `msiexec` of that package with `VMMATE_HOST_MACHINE=x64` (engine patch 0189, the same answer
//! the Inno Setup rule in crates/vmmate/src/inno.rs gives), so the updater sees an AMD64 native
//! machine, as on x64 Windows, and installs its x64 payload, which runs through the emulator. A
//! manifest that admits ARM64 (`arm64`, `x86`, no `arch`) keeps the native answer.
//!
//! Format: the MSI is a compound file (magic `D0 CF 11 E0 A1 B1 1A E1`); the metainstaller is a
//! stream in it and the manifest is stored, not compressed, inside that stream's `B7` resource
//! (a 7z with the Copy method). The scan reads the file once, up to [`SCAN_LIMIT`], for
//! `<systemrequirements` preceded within [`MAX_PRE`] bytes by `<response`, and parses that one tag.
//! Anything unexpected gives `None` (the native answer).

#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::io::Read;

/// The controller's switch: on by default; `0` (trimmed) is the kill switch, which
/// leaves every package with the native answer, as before the flip.
pub const SWITCH: &str = "VMMATE_OMAHA_HOST_X64";

/// Whether the switch's value turns the rule on: anything but `0`, unset included.
pub fn switch_on(v: Option<&OsStr>) -> bool {
    !v.is_some_and(|v| v.to_str().is_some_and(|v| v.trim() == "0"))
}

/// The host machine an installer is run for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    /// The native answer (ARM64 on the native engine).
    Native,
    /// AMD64, as x64 Windows answers (`VMMATE_HOST_MACHINE=x64`).
    X64,
}

/// An offline manifest's `<systemrequirements>` attributes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Requirements {
    pub platform: Option<String>,
    pub arch: Option<String>,
    pub min_os_version: Option<String>,
}

/// `update_client::kArchArm64` and `kArchAmd64`: what the updater calls the host.
pub const ARCH_ARM64: &str = "arm64";
pub const ARCH_X86_64: &str = "x86_64";

/// Bytes of a package read at most. Chrome's manifest lies 4.6 MiB into its 162 MiB MSI, before the
/// browser payload; a manifest past this is not looked for (the native answer).
pub const SCAN_LIMIT: u64 = 64 << 20;
/// `<response` must start at most this many bytes before `<systemrequirements`.
pub const MAX_PRE: usize = 512;
/// The `<systemrequirements ...>` tag is at most this long.
pub const MAX_TAG: usize = 512;
const CHUNK: usize = 1 << 20;
const CFB_MAGIC: &[u8; 8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
const TAG: &[u8] = b"<systemrequirements";
const RESPONSE: &[u8] = b"<response";

/// Chromium's `IsArchitectureCompatible(arch_list, current)` on an engine with no
/// `IsWow64GuestMachineSupported`: a comma-separated list where `-a` excludes host `a`, and a
/// plain entry admits its own host (`x64` is `x86_64`) and, failing that, only `x86` runs on any
/// host. An empty list admits every host. Compared without case, as Omaha 3 does.
pub fn arch_compatible(list: &str, current: &str) -> bool {
    let archs: Vec<String> = list
        .split(',')
        .map(|a| a.trim().to_ascii_lowercase())
        .filter(|a| !a.is_empty())
        .collect();
    let same = |a: &str| a == current || (a == "x64" && current == ARCH_X86_64);
    if archs.iter().any(|a| a.strip_prefix('-').is_some_and(same)) {
        return false;
    }
    let mut plain = archs.iter().filter(|a| !a.starts_with('-')).peekable();
    plain.peek().is_none() || plain.any(|a| same(a) || a == "x86")
}

/// The host a manifest's requirements need: x64 when the updater would refuse the ARM64 host and
/// admit an x64 one, else the native answer. A platform other than Windows keeps the native answer.
pub fn host_for(req: &Requirements) -> Host {
    if req
        .platform
        .as_deref()
        .is_some_and(|p| !p.eq_ignore_ascii_case("win"))
    {
        return Host::Native;
    }
    let arch = req.arch.as_deref().unwrap_or("");
    if !arch_compatible(arch, ARCH_ARM64) && arch_compatible(arch, ARCH_X86_64) {
        Host::X64
    } else {
        Host::Native
    }
}

/// The package an `msiexec` command line installs: the argument after `/i` or `/package` (also
/// with `-`, any case), without surrounding quotes. None for any other command (repair, removal,
/// administrative install) or a missing path.
pub fn msi_package<S: AsRef<str>>(args: &[S]) -> Option<&str> {
    let i = args.iter().position(|a| {
        let a = a.as_ref().trim();
        ["/i", "-i", "/package", "-package"]
            .iter()
            .any(|o| a.eq_ignore_ascii_case(o))
    })?;
    let p = args.get(i + 1)?.as_ref().trim().trim_matches('"');
    (!p.is_empty()).then_some(p)
}

/// The offline manifest's requirements in a Windows Installer package read from `r`: None when it
/// is not a compound file or holds no Omaha manifest in its first `limit` bytes.
pub fn scan_msi<R: Read>(mut r: R, limit: u64) -> Option<Requirements> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic).ok()?;
    if &magic != CFB_MAGIC {
        return None;
    }
    scan(r, limit.saturating_sub(8))
}

/// The first Omaha manifest's requirements in the bytes read from `r` (at most `limit`).
pub fn scan<R: Read>(r: R, limit: u64) -> Option<Requirements> {
    scan_chunked(r, limit, CHUNK)
}

/// [`scan`] reading `chunk` bytes at a time (at least 1): the answer is the same for every chunk
/// size (the tests and the fuzz target `omaha_manifest` check it).
pub fn scan_chunked<R: Read>(r: R, limit: u64, chunk: usize) -> Option<Requirements> {
    let chunk = chunk.max(1);
    let mut r = r.take(limit);
    let mut buf: Vec<u8> = Vec::with_capacity(chunk + MAX_PRE + MAX_TAG);
    let mut from = 0;
    loop {
        let old = buf.len();
        buf.resize(old + chunk, 0);
        let n = read_full(&mut r, &mut buf[old..]);
        buf.truncate(old + n);
        let eof = n < chunk;
        let end = if eof {
            buf.len()
        } else {
            buf.len().saturating_sub(MAX_TAG)
        };
        let hay_end = (end + TAG.len() - 1).min(buf.len());
        let mut i = from;
        while let Some(p) = find(&buf[i.min(hay_end)..hay_end], TAG).map(|p| p + i) {
            if p >= end {
                break;
            }
            if find(&buf[p.saturating_sub(MAX_PRE)..p], RESPONSE).is_some()
                && let Some(req) = parse_tag(&buf[p..(p + MAX_TAG).min(buf.len())])
            {
                return Some(req);
            }
            i = p + 1;
        }
        if eof {
            return None;
        }
        let cut = end.saturating_sub(MAX_PRE);
        buf.drain(..cut);
        from = end - cut;
    }
}

fn read_full<R: Read>(r: &mut R, out: &mut [u8]) -> usize {
    let mut n = 0;
    while n < out.len() {
        match r.read(&mut out[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n
}

/// Where `needle` (non-empty) first starts in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let last = hay.len().checked_sub(needle.len())?;
    let mut i = 0;
    while i <= last {
        let p = hay[i..=last].iter().position(|&b| b == needle[0])? + i;
        if &hay[p..p + needle.len()] == needle {
            return Some(p);
        }
        i = p + 1;
    }
    None
}

/// A `<systemrequirements a="v" .../>` tag (`bytes` starts at `<`, ends anywhere after `>`): its
/// attributes, or None when the tag does not end within the bytes or is malformed. Values are
/// printable ASCII of at most 64 bytes; unknown attributes are skipped.
pub fn parse_tag(bytes: &[u8]) -> Option<Requirements> {
    let body = bytes.strip_prefix(TAG)?;
    let close = body.iter().position(|&b| b == b'>')?;
    let mut s = &body[..close];
    if !s
        .first()
        .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/')
    {
        return None;
    }
    let mut req = Requirements::default();
    loop {
        s = s.trim_ascii_start();
        match s {
            [] | [b'/'] => return Some(req),
            _ => {}
        }
        let name_len = s
            .iter()
            .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':')))
            .unwrap_or(s.len());
        if name_len == 0 {
            return None;
        }
        let name = &s[..name_len];
        s = s[name_len..]
            .trim_ascii_start()
            .strip_prefix(b"=")?
            .trim_ascii_start();
        let q = *s.first().filter(|q| matches!(q, b'"' | b'\''))?;
        let vlen = s[1..].iter().position(|&b| b == q)?;
        let v = &s[1..1 + vlen];
        if v.len() > 64 || !v.iter().all(|b| (0x20..0x7f).contains(b)) {
            return None;
        }
        let v = String::from_utf8(v.to_vec()).ok()?;
        match name {
            b"platform" => req.platform = Some(v),
            b"arch" => req.arch = Some(v),
            b"min_os_version" => req.min_os_version = Some(v),
            _ => {}
        }
        s = &s[2 + vlen..];
    }
}

#[cfg(test)]
mod tests;
