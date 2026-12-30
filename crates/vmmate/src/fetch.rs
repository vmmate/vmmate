//! Host-side installer downloads (product design item 2, eng review T8).
//!
//! An app's installer is fetched on the Mac, never inside the sandbox: HTTPS only, a size
//! cap, resume of a partial download, then a sha256 check against the pin a recipe carries.
//! Only a verified file is staged into an environment, at `C:\vmmate\staged\<slot>\<file>`,
//! below a directory every environment's sandbox profile denies writes to
//! (`policy::STAGED_DIR`), so the installer that runs from it cannot change itself. Each
//! staging gets a folder of its own with a random name that the controller creates (never one
//! that exists already), so no DLL a guest left in the staging folder sits beside the installer.
//! A hash that differs from the
//! pin is refused before anything runs: the publisher shipped a new installer at the same
//! URL and the recipe has not been checked against it.
//!
//! The transfer is Apple's `/usr/bin/curl` (SecureTransport TLS), as `scripts/compat.py`
//! does: VMMate links no TLS stack of its own. It never sees guest input: the URL comes
//! from a pin, never from an app.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;

use crate::error::{Error, Result};
use crate::util::sha256_file;

/// Whether a pin has been checked against the publisher's installer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PinStatus {
    /// Checked and approved: fetched without asking.
    Approved,
    /// Observed once from the publisher's URL but not yet approved; the caller must opt in
    /// (`allow_pending_pin`) and show the user that the pin is pending.
    Pending,
}

/// One installer a recipe depends on: where the publisher serves it and what it must hash to.
#[derive(Debug, Clone, Serialize)]
pub struct Pin {
    /// Catalogue id (e.g. `steam`).
    pub id: &'static str,
    /// App name as users know it, for messages (e.g. "Steam").
    pub app: &'static str,
    /// Publisher name, for messages (e.g. "Valve").
    pub publisher: &'static str,
    pub url: &'static str,
    /// Expected sha256, lowercase hex.
    pub sha256: &'static str,
    /// Expected size in bytes, when known (lets a finished partial skip the network).
    pub size: Option<u64>,
    /// Hard cap; a larger download is refused and deleted.
    pub max_bytes: u64,
    /// Name the file is cached and staged under.
    pub file_name: &'static str,
    pub status: PinStatus,
    /// Where the pin came from (URL page, date observed, who approved it).
    pub provenance: &'static str,
    /// The publisher's Authenticode signer, for a publisher that replaces the file at the same
    /// URL: a download that no longer matches `sha256` is still used when its signature verifies
    /// on the Mac (`vmmate_authenticode`), and its hash is logged for
    /// re-pinning. None: only the pinned bytes.
    #[serde(skip)]
    pub signer: Option<Signer>,
}

/// Who must have signed a replacement for a pinned installer, and since when.
#[derive(Debug, Clone, Copy)]
pub struct Signer {
    /// The signing certificate's subject without CN and serialNumber, exactly.
    pub subject: vmmate_authenticode::Subject,
    /// The pin's floor: the earliest acceptable timestamp (seconds since 1970 UTC), the pinned
    /// file's own, so an older file of the publisher's (or another, older one of its programs)
    /// cannot stand in for the installer.
    pub signed_after: i64,
}

/// Test fixture installer pin for unit and recipe tests.
#[cfg(test)]
pub const SAMPLE: Pin = Pin {
    id: "sample-settings",
    app: "Sample Settings",
    publisher: "VMMate",
    url: "https://downloads.example/sample-settings-setup.exe",
    sha256: "a1b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef0",
    size: Some(65_536),
    max_bytes: 16 << 20,
    file_name: "sample-settings-setup.exe",
    status: PinStatus::Approved,
    signer: None,
    provenance: "test fixture pin for Sample Settings",
};

/// Valve's Windows Steam installer (NSIS bootstrapper, 32-bit; `/S` installs silently with no
/// licence page). Valve publishes no hash; the same bytes have been served since 2024-05-20
/// (Last-Modified) and were checked again on 2026-11-09. Used by "Add Steam" (`vmmate store add
/// steam`, block LS1) only with `VMMATE_STORE_STEAM1=1`.
pub const STEAM: Pin = Pin {
    id: "steam",
    app: "Steam",
    publisher: "Valve",
    url: "https://cdn.akamai.steamstatic.com/client/installer/SteamSetup.exe",
    sha256: "7d3654531c32d941b8cae81c4137fc542172bfa9635f169cb392f245a0a12bcb",
    size: Some(2_380_800),
    max_bytes: 16 << 20,
    file_name: "SteamSetup.exe",
    status: PinStatus::Approved,
    // C=US, ST=Washington, L=Bellevue, O=Valve Corp.; the pinned file's timestamp,
    // 2024-05-20 21:59:32 UTC
    signer: Some(Signer {
        subject: vmmate_authenticode::VALVE,
        signed_after: 1_716_242_372,
    }),
    provenance: "observed 2026-10-14 from Valve's installer URL (docs/compat/licences.md rows \
                 2026-10-14 and 2026-10-19: the Windows Steam client runs in \
                 VMMate); unchanged on 2026-11-09 (2 380 800 bytes, Last-Modified 2024-05-20); \
                 Valve publishes no hash",
};

/// Installers VMMate knows how to fetch (recipes will carry their own pins). Steam's only with
/// its store switch on (`VMMATE_STORE_STEAM1=1`, block LS1).
pub fn known(id: &str) -> Option<&'static Pin> {
    known_in(id, vmmate_store::steam1_enabled())
}

/// [`known`] with the store switch given.
pub fn known_in(id: &str, steam1: bool) -> Option<&'static Pin> {
    #[cfg(test)]
    if id == SAMPLE.id {
        return Some(&SAMPLE);
    }
    pins_in(steam1).find(|p| p.id == id)
}

fn pins_in(steam1: bool) -> impl Iterator<Item = &'static Pin> {
    steam1.then_some(&STEAM).into_iter()
}

/// Ids of every known app installer, for messages and the `fetch_installer` schema.
pub fn known_ids() -> Vec<&'static str> {
    known_ids_in(vmmate_store::steam1_enabled())
}

/// [`known_ids`] with the store switch given.
pub fn known_ids_in(steam1: bool) -> Vec<&'static str> {
    pins_in(steam1).map(|p| p.id).collect()
}

/// A runtime an app needs inside its environment (installers stay offline).
/// The controller fetches the publisher's offline installer on the
/// host against its pin, stages it read-only and runs it silently in the sandbox; the
/// installer never reaches the network (there is none) and is removed again afterwards.
#[derive(Debug, Clone, Serialize)]
pub struct Dependency {
    pub pin: Pin,
    /// Arguments for an unattended install (the publisher's silent mode).
    pub args: &'static [&'static str],
    /// Longest the silent install may take.
    pub timeout_ms: u64,
    /// Proof of a finished install, relative to `drive_c`: path components, where `*` stands
    /// for exactly one directory name (a version directory). Checked before fetching (an
    /// installed dependency is not fetched again) and after the installer exits.
    pub installed: &'static [&'static str],
    /// Runtime DLLs the install must leave in the environment (release-v1d): folder under
    /// `drive_c`, file name, and the PE machine they must be built for. Each must be a real PE file
    /// (not Wine's placeholder for its builtin; [`Self::dlls_missing`] names Wine Mono's
    /// exception) with that machine; checked with `installed`.
    pub dlls: &'static [(&'static str, &'static str, u16)],
    /// The install's commands in order (runtimes-auto); empty: the installer itself with `args`.
    #[serde(skip_serializing_if = "<[Cmd]>::is_empty")]
    pub steps: &'static [Cmd],
    /// The installer is this member of the pinned archive (`oalinst.zip` holds `oalinst.exe`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<Member>,
    /// Offered only with `VMMATE_RUNTIMES_EXTRA=1` (no approved pin yet).
    #[serde(skip)]
    pub extra: bool,
    /// What the environment must already have (paths under `drive_c` as in `installed`, any one
    /// of them), and the refusal when it has none: XNA 4.0 needs .NET Framework 4.
    #[serde(skip)]
    pub requires: Option<(&'static [&'static [&'static str]], &'static str)>,
    /// A folder (under `drive_c`, as in `dlls`) the install must add to the system PATH (the
    /// `Session Manager\Environment` value in `system.reg`); checked with `installed`.
    #[serde(skip)]
    pub on_path: Option<&'static str>,
    /// The install's programs start on the stage-2 loader (`VMMATE_NT_ON=low_image`):
    /// Windows' low 8 GB, so an x64 program based at 0x100000000 without relocations loads.
    #[serde(skip)]
    pub low_image: bool,
    /// The runtime's licence, which its silent install accepts for the person (decision
    /// 2026-11-05): the app then shows [`Dependency::notice`] and records [`Licence`] with the
    /// installer's sha256 (`profile::RuntimeLicence`). None: no notice (VC++, WebView2).
    #[serde(skip)]
    pub licence: Option<Licence>,
}

/// A runtime's licence as the notice and the app's record name it (docs/compat/licences.md).
#[derive(Debug, Clone, Copy)]
pub struct Licence {
    /// The runtime as the notice names it (`DirectX 9 runtime`).
    pub runtime: &'static str,
    pub version: &'static str,
    /// Who grants it (`Microsoft`): the notice says "(Microsoft license)".
    pub holder: &'static str,
    /// The licence's title in the installer.
    pub name: &'static str,
    /// The publisher's page for the runtime and its licence.
    pub url: &'static str,
    /// sha256 of the licence text the installer carries (where licences.md says).
    pub text_sha256: &'static str,
}

/// One command of a dependency's install: `program` is `{file}` (the staged installer), `msiexec`,
/// or a path under `{dir}` (a fresh folder the controller makes for the install and removes after);
/// `{file}` and `{dir}` in `args` are replaced the same way ([`substitute`]).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Cmd {
    pub program: &'static str,
    pub args: &'static [&'static str],
}

/// The file inside a pinned archive that is the installer: extracted on the host from the verified
/// archive ([`extract_member`]) and checked against its own sha256 before it is staged.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Member {
    pub name: &'static str,
    pub sha256: &'static str,
    pub max_bytes: u64,
}

/// PE machine types.
pub const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
pub const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
pub const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;

fn open_pe(p: &Path) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()
}

/// A PE file's machine and whether it is one of Wine's placeholder DLLs (the stand-in for a
/// builtin). None: not a PE file (or a link, or unreadable). Reads 4 KiB at most.
pub fn pe_machine(p: &Path) -> Option<(u16, bool)> {
    pe_machine_of(open_pe(p)?)
}

/// [`pe_machine`] of an open file (None unless it is a regular file).
pub fn pe_machine_of(f: std::fs::File) -> Option<(u16, bool)> {
    pe_marks(f).map(|(m, placeholder, builtin)| (m, placeholder || builtin))
}

fn pe_marks(mut f: std::fs::File) -> Option<(u16, bool, bool)> {
    use std::io::Read as _;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut head = vec![0u8; 4096];
    let mut n = 0;
    while n < head.len() {
        match f.read(&mut head[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    head.truncate(n);
    if !head.starts_with(b"MZ") || head.len() < 0x40 {
        return None;
    }
    let off = u32::from_le_bytes(head[0x3c..0x40].try_into().ok()?) as usize;
    let pe = head.get(off..off.checked_add(6)?)?;
    if &pe[..4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes([pe[4], pe[5]]);
    let stub = &head[..off.min(head.len())];
    let has = |needle: &[u8]| stub.windows(needle.len()).any(|w| w == needle);
    Some((
        machine,
        has(b"Wine placeholder DLL"),
        has(b"Wine builtin DLL"),
    ))
}

/// Whether the PE at `p` is an ARM64X hybrid (machine ARM64 with CHPE metadata), which an x86-64
/// process loads through its ARM64EC view. Reads the whole file (bounded, never through a link).
pub fn is_arm64x_file(p: &Path) -> bool {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    const MAX: u64 = 64 << 20;
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
    else {
        return false;
    };
    if !f.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX) {
        return false;
    }
    let mut bytes = vec![];
    if f.take(MAX).read_to_end(&mut bytes).is_err() {
        return false;
    }
    vmmate_pe::image::Pe::parse(&bytes).is_ok_and(|pe| vmmate_pe::loadcfg::is_arm64x(&pe))
}

/// Microsoft Edge WebView2 Runtime, Evergreen Standalone installer, x64 (it embeds the
/// runtime: nothing is downloaded at install time). Microsoft's own URL: the
/// `go.microsoft.com/fwlink/?linkid=2124701` link resolves to this versioned file; the fwlink
/// moves with every release, so the pin names the file. Microsoft publishes no hash: TOFU,
/// pending approval.
pub const WEBVIEW2: Dependency = Dependency {
    pin: Pin {
        id: "webview2",
        app: "Microsoft Edge WebView2 Runtime",
        publisher: "Microsoft",
        url: "https://msedge.sf.dl.delivery.mp.microsoft.com/filestreamingservice/files/7c7c0e6f-8cb5-406a-8e51-df0c62011e55/MicrosoftEdgeWebView2RuntimeInstallerX64.exe",
        sha256: "2a6add76c37bfa872eb8c2b22d45b3216b8e2a1f193e0774006340ff62ac5fa0",
        size: Some(214_090_448),
        max_bytes: 512 << 20,
        file_name: "MicrosoftEdgeWebView2RuntimeInstallerX64.exe",
        status: PinStatus::Pending,
        signer: None,
        provenance: "observed 2026-10-14 19:45 UTC: go.microsoft.com/fwlink/?linkid=2124701 \
                     (Evergreen Standalone Installer x64 on developer.microsoft.com/microsoft-edge/webview2) \
                     -> this URL, Last-Modified 2026-10-08; installs runtime 155.0.4283.45 (wrapper \
                     MicrosoftEdgeUpdateSetup 1.3.275.13); Microsoft publishes no hash (TOFU)",
    },
    args: &["/silent", "/install"],
    timeout_ms: 900_000,
    installed: &[
        "Program Files (x86)",
        "Microsoft",
        "EdgeWebView",
        "Application",
        "*",
        "msedgewebview2.exe",
    ],
    dlls: &[],
    steps: &[],
    member: None,
    extra: false,
    requires: None,
    on_path: None,
    low_image: false,
    licence: None,
};

/// Microsoft Visual C++ 2015-2022 Redistributable (14.x), the runtime most Windows apps built
/// with Visual Studio need (vcruntime140, msvcp140, concrt140; release-v1 R3). Microsoft's
/// permanent `aka.ms/vs/17/release` links move with every release, so the pins name the
/// versioned files they resolved to; those URLs carry the file's sha256. x64 for x86-64 apps
/// (run through the emulator, ARM64EC), x86 for 32-bit apps (WoW64), arm64 for native ones.
pub const VCREDIST_X64: Dependency = Dependency {
    pin: Pin {
        id: "vcredist-x64",
        app: "Microsoft Visual C++ 2015-2022 Redistributable (x64)",
        publisher: "Microsoft",
        url: "https://download.visualstudio.microsoft.com/download/pr/990c720a-46ce-4dc7-87b9-c2eb615d34b9/CC0FF0EB1DC3F5188AE6300FAEF32BF5BEEBA4BDD6E8E445A9184072096B713B/VC_redist.x64.exe",
        sha256: "cc0ff0eb1dc3f5188ae6300faef32bf5beeba4bdd6e8e445a9184072096b713b",
        size: Some(25_635_768),
        max_bytes: 64 << 20,
        file_name: "VC_redist.x64.exe",
        status: PinStatus::Approved,
        signer: None,
        provenance: "observed 2026-11-03 12:15 UTC: aka.ms/vs/17/release/vc_redist.x64.exe (Microsoft's \
                     permanent link, learn.microsoft.com \"Latest supported Visual C++ Redistributable\") -> this \
                     versioned URL, which carries the file's sha256 itself (checked equal); approved 2026-11-03",
    },
    args: &["/install", "/quiet", "/norestart"],
    timeout_ms: 600_000,
    // the WiX Burn bundle caches itself under its bundle id once it has installed
    installed: &["ProgramData", "Package Cache", "*", "VC_redist.x64.exe"],
    // On an ARM64 Windows (what vmmate's environments are) the x64 bundle installs
    // VC_Runtime_arm64.msi, the runtime x64 apps share with native ones: ARM64X
    // vcruntime140/msvcp140 (ARM64 header) and an ARM64EC vcruntime140_1 (x64 header), all in
    // system32 (rc11 QA: Burn log "Arm64_Check = ARM64", planned package vcRuntime_arm64; an
    // AMD64 expectation called every good install "app exited early with code 0").
    dlls: VCREDIST_ON_ARM64_DLLS,
    steps: &[],
    member: None,
    extra: false,
    requires: None,
    on_path: None,
    low_image: false,
    licence: None,
};

/// The runtime Microsoft's x64 and arm64 bundles both lay down on an ARM64 Windows.
const VCREDIST_ON_ARM64_DLLS: &[(&str, &str, u16)] = &[
    (
        "windows/system32",
        "vcruntime140.dll",
        IMAGE_FILE_MACHINE_ARM64,
    ),
    ("windows/system32", "msvcp140.dll", IMAGE_FILE_MACHINE_ARM64),
    // ARM64EC: its header says x64
    (
        "windows/system32",
        "vcruntime140_1.dll",
        IMAGE_FILE_MACHINE_AMD64,
    ),
];

pub const VCREDIST_X86: Dependency = Dependency {
    pin: Pin {
        id: "vcredist-x86",
        app: "Microsoft Visual C++ 2015-2022 Redistributable (x86)",
        publisher: "Microsoft",
        url: "https://download.visualstudio.microsoft.com/download/pr/990c720a-46ce-4dc7-87b9-c2eb615d34b9/0C09F2611660441084CE0DF425C51C11E147E6447963C3690F97E0B25C55ED64/VC_redist.x86.exe",
        sha256: "0c09f2611660441084ce0df425c51c11e147e6447963c3690f97e0b25c55ed64",
        size: Some(13_953_392),
        max_bytes: 64 << 20,
        file_name: "VC_redist.x86.exe",
        status: PinStatus::Approved,
        signer: None,
        provenance: "observed 2026-11-03 12:15 UTC: aka.ms/vs/17/release/vc_redist.x86.exe (Microsoft's \
                     permanent link, learn.microsoft.com \"Latest supported Visual C++ Redistributable\") -> this \
                     versioned URL, which carries the file's sha256 itself (checked equal); approved 2026-11-03",
    },
    args: &["/install", "/quiet", "/norestart"],
    timeout_ms: 600_000,
    // the WiX Burn bundle caches itself under its bundle id once it has installed
    installed: &["ProgramData", "Package Cache", "*", "VC_redist.x86.exe"],
    dlls: &[
        (
            "windows/syswow64",
            "vcruntime140.dll",
            IMAGE_FILE_MACHINE_I386,
        ),
        ("windows/syswow64", "msvcp140.dll", IMAGE_FILE_MACHINE_I386),
    ],
    steps: &[],
    member: None,
    extra: false,
    requires: None,
    on_path: None,
    low_image: false,
    licence: None,
};

pub const VCREDIST_ARM64: Dependency = Dependency {
    pin: Pin {
        id: "vcredist-arm64",
        app: "Microsoft Visual C++ 2015-2022 Redistributable (arm64)",
        publisher: "Microsoft",
        url: "https://download.visualstudio.microsoft.com/download/pr/d7450eb5-03e1-436d-9e7e-deb5fe4759b3/5139E1440C3A20B92153A4DB561C069A0175AAF76C276C3E5B6F56099EDCF4B0/VC_redist.arm64.exe",
        sha256: "5139e1440c3a20b92153a4db561c069a0175aaf76c276c3e5b6f56099edcf4b0",
        size: Some(11_722_336),
        max_bytes: 64 << 20,
        file_name: "VC_redist.arm64.exe",
        status: PinStatus::Approved,
        signer: None,
        provenance: "observed 2026-11-03 12:15 UTC: aka.ms/vs/17/release/vc_redist.arm64.exe (Microsoft's \
                     permanent link, learn.microsoft.com \"Latest supported Visual C++ Redistributable\") -> this \
                     versioned URL, which carries the file's sha256 itself (checked equal); approved 2026-11-03",
    },
    args: &["/install", "/quiet", "/norestart"],
    timeout_ms: 600_000,
    // the WiX Burn bundle caches itself under its bundle id once it has installed
    installed: &["ProgramData", "Package Cache", "*", "VC_redist.arm64.exe"],
    // the same runtime as the x64 bundle's (vcruntime140_1 is ARM64EC: an x64 header)
    dlls: VCREDIST_ON_ARM64_DLLS,
    steps: &[],
    member: None,
    extra: false,
    requires: None,
    on_path: None,
    low_image: false,
    licence: None,
};

/// Microsoft DirectX End-User Runtimes (June 2010), the last full redistributable: D3DX 9/10/11,
/// D3DCompiler 33-43, XInput 1.1-1.3, XAudio2 2.0-2.7, X3DAudio, XAPOFX, XACT (runtimes-auto).
/// The self-extractor unpacks its cabinets into `{dir}`, then DXSETUP installs what is missing (it
/// is idempotent). Microsoft publishes no hash: TOFU, approved 2026-11-05.
pub const DIRECTX_JUN2010: Dependency = Dependency {
    pin: Pin {
        id: "directx-jun2010",
        app: "Microsoft DirectX End-User Runtimes (June 2010)",
        publisher: "Microsoft",
        url: "https://download.microsoft.com/download/8/4/A/84A35BF1-DAFE-4AE8-82AF-AD2AE20B6B14/directx_Jun2010_redist.exe",
        sha256: "053f76dcbb28802e23341b6a787e3b0791c0fa5c8d4d011b1044172dbf89c73b",
        size: Some(100_275_120),
        max_bytes: 160 << 20,
        file_name: "directx_Jun2010_redist.exe",
        status: PinStatus::Approved,
        signer: None,
        provenance: "observed 2026-11-05 UTC (also A3's corpus 2026-11-04): Microsoft \
                     Download Center id 8109, Last-Modified 2025-02-14; Microsoft publishes no hash (TOFU); \
                     approved 2026-11-05",
    },
    args: &[],
    timeout_ms: 900_000,
    // a real 32-bit D3DX9 43 (Wine's placeholder for its builtin does not count)
    installed: &["windows", "syswow64", "d3dx9_43.dll"],
    dlls: &[("windows/syswow64", "d3dx9_43.dll", IMAGE_FILE_MACHINE_I386)],
    steps: &[
        Cmd {
            program: "{file}",
            args: &["/Q", "/T:{dir}"],
        },
        Cmd {
            program: "{dir}\\DXSETUP.exe",
            args: &["/silent"],
        },
    ],
    member: None,
    extra: false,
    requires: None,
    on_path: None,
    // DXSETUP runs the 2005 x64 infinst.exe (Feb2005_d3dx9_24_x64.cab): no relocations, based at
    // 0x100000000, where stage 1's __TEXT sits (c0000018)
    low_image: true,
    licence: Some(Licence {
        runtime: "DirectX 9 runtime",
        version: "9.29.1974 (June 2010)",
        holder: "Microsoft",
        name: "Microsoft Software License Terms, Microsoft DirectX End User Runtime",
        url: "https://www.microsoft.com/en-us/download/details.aspx?id=8109",
        text_sha256: "55eaf19bbbbcc80e36e22e3bac1842413376874505b4927abd7eb0c203987771",
    }),
};

/// Microsoft XNA Framework Redistributable 4.0 (32-bit assemblies in the GAC; XNA 4.0 games).
pub const XNA40: Dependency = Dependency {
    pin: Pin {
        id: "xna40",
        app: "Microsoft XNA Framework Redistributable 4.0",
        publisher: "Microsoft",
        url: "https://download.microsoft.com/download/A/C/2/AC2C903B-E6E8-42C2-9FD7-BEBAC362A930/xnafx40_redist.msi",
        sha256: "47260420773a20443fb1e38a89b7f39c5237a80a842de598e6c8f7f90a3bbd6d",
        size: Some(7_054_848),
        max_bytes: 32 << 20,
        file_name: "xnafx40_redist.msi",
        status: PinStatus::Approved,
        signer: None,
        provenance: "observed 2026-11-05 UTC (also A3's corpus 2026-11-04): Microsoft \
                     Download Center id 20914, product 4.0.20823.0, Last-Modified 2025-02-14; Microsoft \
                     publishes no hash (TOFU); approved 2026-11-05",
    },
    args: &[],
    timeout_ms: 600_000,
    installed: &[
        "windows",
        "Microsoft.NET",
        "assembly",
        "GAC_32",
        "Microsoft.Xna.Framework",
        "*",
        "Microsoft.Xna.Framework.dll",
    ],
    dlls: &[],
    steps: &[Cmd {
        program: "msiexec",
        args: &["/i", "{file}", "/qn", "/norestart"],
    }],
    member: None,
    extra: true,
    // the MSI's launch condition: .NET Framework 4 (Microsoft's, or Wine Mono's 4.5 profile)
    requires: Some((
        &[
            &[
                "windows",
                "Microsoft.NET",
                "Framework",
                "v4.0.30319",
                "mscorlib.dll",
            ],
            &[
                "windows",
                "mono",
                "mono-2.0",
                "lib",
                "mono",
                "4.5",
                "mscorlib.dll",
            ],
        ],
        "XNA 4.0 needs the .NET Framework 4 in the environment (Wine Mono, or the win64-v2-pro \
         base); this one has neither, so its installer would stop (exit 1603); nothing was run",
    )),
    on_path: None,
    low_image: false,
    licence: Some(Licence {
        runtime: "XNA Framework 4.0",
        version: "4.0.20823.0",
        holder: "Microsoft",
        name: "Microsoft Software License Terms, Microsoft XNA Framework 4.0",
        url: "https://www.microsoft.com/en-us/download/details.aspx?id=20914",
        text_sha256: "3cd04347e250dfb027c3520eaf87c49a0ced1ca60c411d194f4efc9e09ddc689",
    }),
};

/// OpenAL 2.0.7.0 (Creative's installer: OpenAL32.dll and wrap_oal.dll, 32- and 64-bit). openal.org
/// serves it zipped; the zip and the installer inside it are pinned separately.
pub const OPENAL: Dependency = Dependency {
    pin: Pin {
        id: "openal",
        app: "OpenAL (Creative OpenAL installer 2.0.7.0)",
        publisher: "Creative Technology",
        url: "https://www.openal.org/downloads/oalinst.zip",
        sha256: "d165bcb7628fd950d14847585468cc11943b2a1da92a59a839d397c68f9d4b06",
        size: Some(590_434),
        max_bytes: 8 << 20,
        file_name: "oalinst.zip",
        status: PinStatus::Approved,
        signer: None,
        provenance: "observed 2026-11-05 UTC (also A3's corpus 2026-11-04): openal.org \
                     Downloads, Last-Modified 2015-07-25, member oalinst.exe dated 2009-06-03; no published \
                     hash (TOFU); approved 2026-11-05",
    },
    args: &["/s"],
    timeout_ms: 300_000,
    installed: &["windows", "syswow64", "OpenAL32.dll"],
    dlls: &[("windows/syswow64", "OpenAL32.dll", IMAGE_FILE_MACHINE_I386)],
    steps: &[],
    member: Some(Member {
        name: "oalinst.exe",
        sha256: "b8f39714d41e009f75efb183c37100f2cbabb71784bbd243be881ac5b42d86fd",
        max_bytes: 16 << 20,
    }),
    extra: true,
    requires: None,
    on_path: None,
    low_image: false,
    licence: Some(Licence {
        runtime: "OpenAL runtime",
        version: "2.0.7.0",
        holder: "Creative",
        name: "Creative Labs OpenAL installer licence",
        url: "https://www.openal.org/downloads/",
        text_sha256: "56fdad705eef25fe6abda55580542d14816bad859801fa982c796af22a3bd72e",
    }),
};

/// The PhysX MSI's Common folder (under `drive_c`).
const PHYSX_COMMON: &str = "Program Files (x86)/NVIDIA Corporation/PhysX/Common";

/// NVIDIA PhysX Legacy System Software 9.13.0604: the PhysX 2.x runtime (PhysXLoader, PhysXCore)
/// games from about 2007-2009 load; newer PhysX ships with the game.
pub const PHYSX_LEGACY: Dependency = Dependency {
    pin: Pin {
        id: "physx-legacy",
        app: "NVIDIA PhysX Legacy System Software 9.13.0604",
        publisher: "NVIDIA",
        url: "https://us.download.nvidia.com/Windows/9.13.0604/PhysX-9.13.0604-SystemSoftware-Legacy.msi",
        sha256: "2b78df4a9004f5c4220d62c363709e5ac5e2e58df9f2284df0254cbfa4970d91",
        size: Some(20_154_368),
        max_bytes: 64 << 20,
        file_name: "PhysX-9.13.0604-SystemSoftware-Legacy.msi",
        status: PinStatus::Approved,
        signer: None,
        provenance: "observed 2026-11-05 UTC: the \"Download Now\" link of \
                     nvidia.com/en-us/drivers/physx/9_13_0604/physx-9-13-0604-legacy-driver, Last-Modified \
                     2013-07-18; NVIDIA publishes no hash (TOFU); approved 2026-11-05",
    },
    args: &[],
    timeout_ms: 600_000,
    // the MSI installs the loaders in its Common folder, puts that folder on the system PATH and
    // removes older copies from the system folder (its File, Environment and RemoveFile tables)
    installed: &[
        "Program Files (x86)",
        "NVIDIA Corporation",
        "PhysX",
        "Common",
        "PhysXLoader.dll",
    ],
    dlls: &[(PHYSX_COMMON, "PhysXLoader.dll", IMAGE_FILE_MACHINE_I386)],
    steps: &[Cmd {
        program: "msiexec",
        args: &["/i", "{file}", "/qn", "/norestart"],
    }],
    member: None,
    extra: true,
    requires: None,
    on_path: Some(PHYSX_COMMON),
    low_image: false,
    licence: Some(Licence {
        runtime: "PhysX legacy runtime",
        version: "9.13.0604",
        holder: "NVIDIA",
        name: "NVIDIA PhysX Driver End User License Agreement",
        url: "https://www.nvidia.com/en-us/drivers/physx/9_13_0604/physx-9-13-0604-legacy-driver/",
        text_sha256: "7907e010a779a658afbf00125b998043812246cb83cb82468518f9b0dc459f4a",
    }),
};

/// The runtimes above for x86-64 programs: the same installers, whose proofs also hold the 64-bit
/// DLLs (in system32; PhysX's PhysXLoader64 in its Common folder): an x86-64 program loads those,
/// and the 32-bit ones alone would let a failed 64-bit install count as done.
pub const DIRECTX_JUN2010_X64: Dependency = Dependency {
    pin: Pin {
        id: "directx-jun2010-x64",
        ..DIRECTX_JUN2010.pin
    },
    dlls: &[
        ("windows/syswow64", "d3dx9_43.dll", IMAGE_FILE_MACHINE_I386),
        ("windows/system32", "d3dx9_43.dll", IMAGE_FILE_MACHINE_AMD64),
    ],
    ..DIRECTX_JUN2010
};

pub const OPENAL_X64: Dependency = Dependency {
    pin: Pin {
        id: "openal-x64",
        ..OPENAL.pin
    },
    dlls: &[
        ("windows/syswow64", "OpenAL32.dll", IMAGE_FILE_MACHINE_I386),
        ("windows/system32", "OpenAL32.dll", IMAGE_FILE_MACHINE_AMD64),
    ],
    ..OPENAL
};

pub const PHYSX_LEGACY_X64: Dependency = Dependency {
    pin: Pin {
        id: "physx-legacy-x64",
        ..PHYSX_LEGACY.pin
    },
    dlls: &[
        (PHYSX_COMMON, "PhysXLoader.dll", IMAGE_FILE_MACHINE_I386),
        (PHYSX_COMMON, "PhysXLoader64.dll", IMAGE_FILE_MACHINE_AMD64),
    ],
    ..PHYSX_LEGACY
};

/// Wine Mono 10.4.1 (.NET Framework support): packed with VMMate (never fetched at run time;
/// `monort`). Runs the MSI silently, then Mono's 64-bit stand-in installer (`scripts/base-full.sh`).
pub const WINE_MONO: Dependency = Dependency {
    pin: Pin {
        id: "wine-mono",
        app: ".NET Framework support",
        publisher: "The Wine Project",
        url: "https://dl.winehq.org/wine/wine-mono/10.4.1/wine-mono-10.4.1-x86.msi",
        sha256: crate::monort::SHA256,
        size: Some(crate::monort::BYTES),
        max_bytes: 128 << 20,
        file_name: crate::monort::FILE,
        status: PinStatus::Approved,
        signer: None,
        provenance: "same bytes Wine's own dlls/appwiz.cpl/addons.c pins and \
                     scripts/base-full.sh installs (packed with VMMate, never fetched at run time)",
    },
    args: &[],
    timeout_ms: 600_000,
    // the last file of the last step (the end of `dotnetfakedlls.inf`): an install stopped halfway
    // never counts as done
    installed: &[
        "windows",
        "Microsoft.NET",
        "Framework64",
        "v4.0.30319",
        "diasymreader.dll",
    ],
    dlls: &[
        (
            "windows/mono/mono-2.0/bin",
            "libmono-2.0-x86.dll",
            IMAGE_FILE_MACHINE_I386,
        ),
        (
            "windows/mono/mono-2.0/bin",
            "libmono-2.0-x86_64.dll",
            IMAGE_FILE_MACHINE_AMD64,
        ),
    ],
    steps: &[
        Cmd {
            program: "msiexec",
            args: &["/i", "{file}", "/qn"],
        },
        Cmd {
            program: crate::monort::FAKES_INSTALLER,
            args: &[crate::monort::FAKES_INF],
        },
    ],
    member: None,
    extra: false,
    requires: None,
    on_path: None,
    low_image: false,
    licence: None,
};

const DEPENDENCIES: [&Dependency; 11] = [
    &WEBVIEW2,
    &VCREDIST_X64,
    &VCREDIST_X86,
    &VCREDIST_ARM64,
    &DIRECTX_JUN2010,
    &XNA40,
    &OPENAL,
    &PHYSX_LEGACY,
    &DIRECTX_JUN2010_X64,
    &OPENAL_X64,
    &PHYSX_LEGACY_X64,
];

/// Dependencies VMMate can install into an environment (`install_dependency`); the `extra` ones
/// only with `VMMATE_RUNTIMES_EXTRA=1`.
pub fn dependency(id: &str) -> Option<&'static Dependency> {
    dependency_in(id, crate::layers::extra_runtimes_enabled())
}

/// [`dependency`] with the extra runtimes offered or not.
pub fn dependency_in(id: &str, extra: bool) -> Option<&'static Dependency> {
    if id == WINE_MONO.pin.id {
        return crate::monort::packed().is_some().then_some(&WINE_MONO);
    }
    DEPENDENCIES
        .into_iter()
        .find(|d| d.pin.id == id && (extra || !d.extra))
}

/// Ids of every known dependency, for messages and the `install_dependency` schema.
pub fn dependency_ids() -> Vec<&'static str> {
    dependency_ids_in(crate::layers::extra_runtimes_enabled())
}

/// [`dependency_ids`] with the extra runtimes offered or not.
pub fn dependency_ids_in(extra: bool) -> Vec<&'static str> {
    DEPENDENCIES
        .iter()
        .filter(|d| extra || !d.extra)
        .map(|d| d.pin.id)
        .collect()
}

/// The Visual C++ 2015-2022 runtime DLLs (redistributable 14.x): any of them missing means the
/// redistributable for the program's machine.
const VC14_DLLS: &[&str] = &[
    "vcruntime140",
    "vcruntime140_1",
    "concrt140",
    "vccorlib140",
    "vcomp140",
];
const VC14_PREFIXES: &[&str] = &["msvcp140", "mfc140", "vcamp140"];

/// The catalogue runtime that provides `dll` (as `importcheck` names it, any case, with or
/// without `.dll`) for a program of import-check machine `machine` ("x86_64", "i386", "arm64").
/// `None`: none of ours (Wine's builtins, or an unknown DLL that stays an import gap).
/// docs/designs/no-bottles.md §3.3: the pre-launch runtime plan.
pub fn runtime_for_dll(dll: &str, machine: &str) -> Option<&'static str> {
    runtime_for_dll_in(dll, machine, crate::layers::extra_runtimes_enabled())
}

/// [`runtime_for_dll`] with the extra runtimes (DirectX June 2010, OpenAL, PhysX legacy) offered or
/// not (runtimes-auto). Their DLLs are those of [`vmmate_compatdb::redist_for_dll`] (A3's list: the
/// SDK-only D3DCompiler/D3DCSX 44-46 stay out), for x86 programs and, through the `-x64` entries
/// whose proofs add the 64-bit DLLs, x86-64 ones. XNA is not a DLL import: installer intel's
/// need (4.0 or 3.1, from the CLR version) routes it ([`route_need`]).
pub fn runtime_for_dll_in(dll: &str, machine: &str, extra: bool) -> Option<&'static str> {
    let d = dll.to_ascii_lowercase();
    let d = d.strip_suffix(".dll").unwrap_or(&d);
    let vc = VC14_DLLS.contains(&d) || VC14_PREFIXES.iter().any(|p| d.starts_with(p));
    if !vc {
        if !matches!(machine, "x86_64" | "i386") {
            return None;
        }
        let id = vmmate_compatdb::redist_for_dll(d)?;
        // x86-64 programs: the runtime whose proof also holds its 64-bit DLLs in system32
        let id = match (machine, id) {
            ("x86_64", "directx-jun2010") => DIRECTX_JUN2010_X64.pin.id,
            ("x86_64", "openal") => OPENAL_X64.pin.id,
            ("x86_64", "physx-legacy") => PHYSX_LEGACY_X64.pin.id,
            (_, id) => id,
        };
        return dependency_in(id, extra).map(|dep| dep.pin.id);
    }
    match machine {
        "x86_64" => Some(VCREDIST_X64.pin.id),
        "i386" => Some(VCREDIST_X86.pin.id),
        "arm64" => Some(VCREDIST_ARM64.pin.id),
        _ => None,
    }
}

/// What the controller does with a redistributable installer intel says a program needs (A3's
/// `Need::id`; docs/designs/runtimes-auto.md).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeedRoute {
    /// Install this catalogue dependency: nothing else would see the need (XNA's assemblies are
    /// .NET references, not DLL imports).
    Install(&'static str),
    /// This dependency, installed only when the import check finds one of its DLLs missing
    /// (`runtime_for_dll`): the engine's builtins or the app's own copy come first.
    ImportCheck(&'static str),
    /// Not installable by this build, and why.
    Unavailable(String),
}

/// .NET is a base route, never one silent installer (release-v1.md, redistributables).
pub const DOTNET_ROUTE: &str = "needs the .NET Framework: VMMate installs it only through the \
     win64-v2-pro base route (scripts/base-pro.py: Wine Mono removed and registry steps, not one \
     silent installer); not installed here";

/// The route for need `id` with the extra runtimes offered or not.
pub fn route_need(id: &str, extra: bool) -> NeedRoute {
    route_need_in(id, extra, crate::monort::packed().is_some())
}

/// [`route_need`] with whether the packed Wine Mono installer is present given explicitly.
pub(crate) fn route_need_in(id: &str, extra: bool, has_mono: bool) -> NeedRoute {
    match id {
        "dotnetfx" if has_mono => NeedRoute::Install(WINE_MONO.pin.id),
        "dotnetfx" | "dotnet-desktop-runtime" => NeedRoute::Unavailable(DOTNET_ROUTE.into()),
        "dotnet-runtime" => NeedRoute::Unavailable(
            "needs the .NET runtime (Core); not installable by this build".into(),
        ),
        _ => match DEPENDENCIES.iter().find(|d| d.pin.id == id) {
            Some(d) if d.pin.id == XNA40.pin.id && extra => NeedRoute::Install(d.pin.id),
            Some(d) if d.pin.id == XNA40.pin.id => {
                NeedRoute::Unavailable("off (VMMATE_RUNTIMES_EXTRA)".into())
            }
            Some(d) if d.pin.id != WEBVIEW2.pin.id => NeedRoute::ImportCheck(d.pin.id),
            _ => NeedRoute::Unavailable(format!("{id}: not installable by this build")),
        },
    }
}

/// Runtimes vmmate knows a DLL belongs to but cannot install in this build (no approved pin),
/// named in the plan so the result says what is missing.
pub fn runtime_unavailable(dll: &str) -> Option<&'static str> {
    let d = dll.to_ascii_lowercase();
    let d = d.strip_suffix(".dll").unwrap_or(&d);
    if d.starts_with("microsoft.xna.") {
        return Some("xna40");
    }
    None
}

impl Dependency {
    /// The install's commands: `steps`, or the installer itself with `args`.
    pub fn commands(&self) -> Vec<(String, Vec<String>)> {
        if self.steps.is_empty() {
            return vec![(
                "{file}".into(),
                self.args.iter().map(|a| a.to_string()).collect(),
            )];
        }
        self.steps
            .iter()
            .map(|c| {
                (
                    c.program.to_string(),
                    c.args.iter().map(|a| a.to_string()).collect(),
                )
            })
            .collect()
    }

    /// Why this dependency cannot be installed into `drive_c` (what it requires is missing), if so.
    pub fn refused_in(&self, drive_c: &Path) -> Option<&'static str> {
        let (any_of, why) = self.requires?;
        let found =
            real_folder(drive_c) && any_of.iter().any(|p| walk_installed(drive_c, p).is_some());
        (!found).then_some(why)
    }

    /// The one line the app shows after a silent install accepted the runtime's licence; None
    /// without [`Self::licence`] or when a consent screen covers the component.
    pub fn notice(&self) -> Option<String> {
        if vmmate_store::consent::of_dependency(self.pin.id).is_some() {
            return None;
        }
        self.licence
            .map(|l| format!("VMMate installed {} ({} license)", l.runtime, l.holder))
    }

    /// The file staged into the environment: the archive member, or the download itself.
    pub fn staged_name(&self) -> &'static str {
        self.member.map_or(self.pin.file_name, |m| m.name)
    }

    /// The first existing path matching `installed` under `drive_c` (the newest version
    /// directory first), if any. Never follows a symlink: the environment is guest-writable.
    pub fn installed_at(&self, drive_c: &Path) -> Option<PathBuf> {
        if self.installed.is_empty() || !real_folder(drive_c) {
            return None;
        }
        let at = walk_installed(drive_c, self.installed)?;
        (self.dlls_missing(drive_c).is_empty() && self.path_missing(drive_c).is_none())
            .then_some(at)
    }

    /// `on_path` as a `C:\` path when the environment's system PATH does not hold it.
    pub fn path_missing(&self, drive_c: &Path) -> Option<String> {
        let dir = self.on_path?;
        let want = format!("C:\\{}", dir.replace('/', "\\"));
        let hive = drive_c.parent().map(|env| {
            crate::guestfs::read_capped_one_link(env, &env.join("system.reg"), 256 << 20)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
        });
        let found = system_path(&hive.unwrap_or_default()).is_some_and(|p| path_holds(&p, &want));
        (!found).then_some(want)
    }

    /// The runtime DLLs (`dlls`) that are not in place: missing, not a PE file, Wine's
    /// placeholder, or built for another machine. Each with what was found. Wine Mono's own DLLs
    /// carry Wine's builtin mark, so for it only the placeholder mark counts.
    pub fn dlls_missing(&self, drive_c: &Path) -> Vec<serde_json::Value> {
        let mut out = vec![];
        let ignore_builtin = self.pin.id == WINE_MONO.pin.id;
        for (dir, file, want) in self.dlls {
            let p = drive_c.join(dir).join(file);
            let marks = match crate::env::no_symlinks_in_parents(drive_c, &p) {
                Ok(()) if real_folder(drive_c) => open_pe(&p).and_then(pe_marks),
                _ => None,
            };
            let found = marks
                .map(|(m, placeholder, builtin)| (m, placeholder || (builtin && !ignore_builtin)));
            // an x64 slot also takes an ARM64X hybrid (its ARM64EC view is machine AMD64): what
            // the redistributable installs on ARM64 Windows and our arm64 engines
            let ok = match found {
                Some((m, false)) if m == *want => true,
                Some((IMAGE_FILE_MACHINE_ARM64, false)) if *want == IMAGE_FILE_MACHINE_AMD64 => {
                    is_arm64x_file(&p)
                }
                _ => false,
            };
            if !ok {
                out.push(serde_json::json!({
                    "dll": format!("C:\\{}\\{file}", dir.replace('/', "\\")),
                    "want_machine": format!("{want:#06x}"),
                    "found": match found {
                        None => "missing or not a PE file".to_string(),
                        Some((_, true)) => "Wine's placeholder (the builtin)".to_string(),
                        Some((m, false)) => format!("machine {m:#06x}"),
                    },
                }));
            }
        }
        out
    }
}

/// `drive_c` itself, which the walks start from: never a link.
/// The system PATH in a `system.reg` text (`Session Manager\Environment`, value `PATH` in any
/// case). Wine's `CurrentControlSet` is a link to `ControlSet001`, so the hive keeps the value under
/// `ControlSet001` (vmmate-server reg.rs); a hive that stores `CurrentControlSet` itself is read
/// when it has no `ControlSet001` value.
fn system_path(hive: &str) -> Option<String> {
    const KEYS: [&str; 2] = [
        "[system\\\\controlset001\\\\control\\\\session manager\\\\environment]",
        "[system\\\\currentcontrolset\\\\control\\\\session manager\\\\environment]",
    ];
    let mut found: [Option<String>; 2] = [None, None];
    let mut inside: Option<usize> = None;
    for line in hive.lines() {
        if line.starts_with('[') {
            let l = line.to_ascii_lowercase();
            inside = KEYS.iter().position(|k| l.starts_with(k));
            continue;
        }
        let Some(i) = inside else { continue };
        if let Some((name, val)) = line.split_once('=')
            && name.eq_ignore_ascii_case("\"path\"")
            && found[i].is_none()
        {
            found[i] = crate::apps::reg_string(val.trim());
        }
    }
    let [set001, current] = found;
    set001.or(current)
}

/// Whether the PATH value `path` has the entry `dir` (a `C:\` path): any case, a trailing `\`
/// or not, `%SystemDrive%`, `%ProgramFiles%` and `%ProgramFiles(x86)%` expanded as in a 64-bit
/// environment.
fn path_holds(path: &str, dir: &str) -> bool {
    let norm = |e: &str| {
        e.trim()
            .to_ascii_lowercase()
            .replace("%programfiles(x86)%", "c:\\program files (x86)")
            .replace("%programfiles%", "c:\\program files")
            .replace("%systemdrive%", "c:")
            .trim_end_matches('\\')
            .to_string()
    };
    let want = norm(dir);
    path.split(';').any(|e| norm(e) == want)
}

fn real_folder(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn walk_installed(dir: &Path, rest: &[&str]) -> Option<PathBuf> {
    let Some((first, tail)) = rest.split_first() else {
        return Some(dir.to_path_buf());
    };
    let real = |p: &Path, file: bool| {
        std::fs::symlink_metadata(p).is_ok_and(|m| {
            let t = m.file_type();
            !t.is_symlink() && if file { t.is_file() } else { t.is_dir() }
        })
    };
    if *first == "*" {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| real(p, false))
            .collect();
        dirs.sort();
        return dirs.iter().rev().find_map(|p| walk_installed(p, tail));
    }
    if first.is_empty() || *first == ".." || first.contains(['/', '\\']) {
        return None;
    }
    let p = dir.join(first);
    if real(&p, tail.is_empty()) {
        walk_installed(&p, tail)
    } else {
        None
    }
}

/// A `{dir}`-relative path from an installer's steps (`DXSETUP.exe`, `sub\\a.msi`): components of
/// `[A-Za-z0-9._-]` only, none empty, `.` or `..`. Steps can come from a file's bytes (installer
/// intel), so anything else is refused before it runs.
fn dir_relative_ok(rest: &str) -> bool {
    !rest.is_empty()
        && rest.split('\\').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

/// Windows Installer's client in every environment: a bare `msiexec` is not a C:\ path, which
/// the runner (`dos_to_host`) requires.
pub const MSIEXEC: &str = "C:\\windows\\system32\\msiexec.exe";

/// One install command with `{file}` (the staged installer's C:\ path) and `{dir}` (the install's
/// scratch folder, None: there is none) put in. `program` must be `{file}`, `msiexec` or
/// `{dir}\\<path>.exe|.msi`; an argument may hold `{dir}` only as a whole path (`/T:{dir}`,
/// `{dir}\\x.msi`); no control characters, and nothing in braces may be left.
pub fn substitute(
    program: &str,
    args: &[String],
    file: &str,
    dir: Option<&str>,
) -> Result<(String, Vec<String>)> {
    let bad = |why: String| {
        Err(Error::PolicyViolation(format!(
            "install step refused: {why}"
        )))
    };
    let need_dir = || dir.ok_or_else(|| Error::InvalidArgument("install step uses {dir}".into()));
    let prog = match program {
        "{file}" => file.to_string(),
        "msiexec" => MSIEXEC.to_string(),
        p if p == crate::monort::FAKES_INSTALLER => p.to_string(),
        p => match p.strip_prefix("{dir}\\") {
            Some(rest)
                if dir_relative_ok(rest)
                    && [".exe", ".msi"]
                        .iter()
                        .any(|x| rest.to_ascii_lowercase().ends_with(x)) =>
            {
                format!("{}\\{rest}", need_dir()?)
            }
            _ => return bad(format!("program {p:?}")),
        },
    };
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        if a.chars().any(char::is_control) {
            return bad(format!("argument {a:?}"));
        }
        // {dir} is found in the step's own argument, before {file} is put in: an installer path
        // holding the text "{dir}" is never taken for the placeholder
        let mut s = a.clone();
        if let Some(at) = a.find("{dir}") {
            let tail = &a[at + "{dir}".len()..];
            let ok = a[at + 1..].find("{dir}").is_none()
                && (tail.is_empty() || tail.strip_prefix('\\').is_some_and(dir_relative_ok));
            if !ok {
                return bad(format!("argument {a:?}"));
            }
            s = format!("{}{}{tail}", &a[..at], need_dir()?);
        }
        let s = s.replace("{file}", file);
        if a.replace("{file}", "")
            .replace("{dir}", "")
            .contains(['{', '}'])
        {
            return bad(format!("argument {a:?}"));
        }
        out.push(s);
    }
    Ok((prog, out))
}

/// The installer inside a verified archive: `m.name` taken out with macOS's `/usr/bin/unzip -p` into
/// the archive's cache folder (`<cache>/<sha256>/`, the controller's own) and checked against its
/// own sha256; a cached copy that still matches is reused. Only for a pinned archive whose hash
/// matched (`fetched`), with a constant member name.
#[allow(
    clippy::disallowed_methods,
    reason = "Apple's unzip on the host, never an engine process; a pinned archive and a constant name"
)]
pub fn extract_member(fetched: &Fetched, m: &Member) -> Result<PathBuf> {
    use std::io::Read as _;
    let valid = !m.name.is_empty()
        && !m.name.starts_with(['.', '-'])
        && m.name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(Error::InvalidArgument(format!(
            "bad member name {:?}",
            m.name
        )));
    }
    let dir = fetched
        .path
        .parent()
        .ok_or_else(|| Error::InvalidArgument("archive has no folder".into()))?;
    let out = dir.join(m.name);
    if out.is_file() && sha256_file(&out)? == m.sha256 {
        return Ok(out);
    }
    // one partial per extraction: two installs at once never share it
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let part = dir.join(format!(
        "{}.{}-{}.part",
        m.name,
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut child = std::process::Command::new("/usr/bin/unzip")
        .env_clear()
        .arg("-p")
        .arg(&fetched.path)
        .arg(m.name)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| Error::io_path("run unzip on", &fetched.path, e))?;
    let copied = (|| -> std::io::Result<u64> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)?;
        let stdout = child.stdout.take().ok_or(std::io::ErrorKind::BrokenPipe)?;
        std::io::copy(&mut stdout.take(m.max_bytes + 1), &mut f)
    })();
    if !copied.as_ref().is_ok_and(|n| *n <= m.max_bytes) {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|e| Error::io_path("run unzip on", &fetched.path, e))?;
    let n = match copied {
        Ok(n) => n,
        Err(e) => {
            let _ = remove(&part);
            return Err(Error::io_path("extract", &part, e));
        }
    };
    if !status.success() || n > m.max_bytes {
        let _ = remove(&part);
        return Err(Error::HashMismatch(format!(
            "{} from {}: unzip {status}, {n} bytes (cap {}); nothing was run",
            m.name,
            fetched.path.display(),
            m.max_bytes
        )));
    }
    let got = sha256_file(&part)?;
    if got != m.sha256 {
        let _ = remove(&part);
        return Err(Error::HashMismatch(format!(
            "{} from {} has sha256 {got}, expected {}; removed, nothing was run",
            m.name,
            fetched.path.display(),
            m.sha256
        )));
    }
    std::fs::rename(&part, &out).map_err(|e| Error::io_path("rename", &part, e))?;
    Ok(out)
}

/// A verified installer in the host cache.
#[derive(Debug, Clone, Serialize)]
pub struct Fetched {
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
    /// Already cached and verified: no network used.
    pub cached: bool,
    /// Bytes a previous partial download contributed (0: fresh).
    pub resumed_from: u64,
    pub download_ms: u64,
    /// Not the pinned bytes: accepted by the publisher's signature ([`Pin::signer`]).
    pub signature: Option<Signature>,
}

/// An installer accepted by its publisher's Authenticode signature instead of its pin.
#[derive(Debug, Clone, Serialize)]
pub struct Signature {
    /// The signer's subject O.
    pub publisher: String,
    /// The timestamp's time, seconds since 1970 UTC.
    pub signed_at: i64,
    /// The pin it replaces (re-pin to the fetched sha256).
    pub pinned_sha256: &'static str,
}

/// The installer as the environment sees it.
#[derive(Debug, Clone, Serialize)]
pub struct Staged {
    pub host_path: PathBuf,
    pub dos_path: String,
    /// The run's own folder below `policy::STAGED_DIR` ([`stage_slot`]).
    pub slot: String,
}

/// Downloads into `<cache>/<sha256>/<file>` (partial: `<file>.part`).
pub struct Fetcher {
    cache: PathBuf,
    curl: PathBuf,
    /// Tests only: accept `file://` URLs (no network in tests).
    allow_file_urls: bool,
    /// Set while a transfer runs: curl is killed, the partial stays for the next attempt.
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

/// The sentence the design asks for when a pin no longer matches (design item 2).
pub fn new_installer_message(pin: &Pin) -> String {
    format!(
        "{} released a new {} installer; this recipe hasn't been checked against it yet.",
        pin.publisher, pin.app
    )
}

impl Fetcher {
    pub fn new(cache: PathBuf) -> Self {
        Self {
            cache,
            curl: PathBuf::from("/usr/bin/curl"),
            allow_file_urls: false,
            cancel: None,
        }
    }

    #[cfg(test)]
    fn for_tests(cache: PathBuf) -> Self {
        Self {
            allow_file_urls: true,
            ..Self::new(cache)
        }
    }

    /// Only `https://` URLs without credentials, whitespace or control characters.
    fn check_url(&self, url: &str) -> Result<()> {
        let bad = |why: &str| {
            Err(Error::PolicyViolation(format!(
                "installer URL {url:?}: {why}"
            )))
        };
        if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return bad("whitespace or control characters");
        }
        if let Some(rest) = url.strip_prefix("https://") {
            let host = rest.split('/').next().unwrap_or("");
            if host.is_empty() || host.contains('@') {
                return bad("needs a host and no credentials");
            }
            return Ok(());
        }
        if self.allow_file_urls && url.starts_with("file:///") {
            return Ok(());
        }
        bad("only https:// downloads are allowed")
    }

    fn check_pin(pin: &Pin) -> Result<()> {
        let hex = pin.sha256.len() == 64
            && pin
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !hex {
            return Err(Error::InvalidArgument(format!(
                "pin {}: sha256 must be 64 lowercase hex digits",
                pin.id
            )));
        }
        let name = pin.file_name;
        if name.is_empty()
            || name.starts_with('.')
            || name.contains(['/', '\\', ':', '\0'])
            || name.ends_with(".part")
        {
            return Err(Error::InvalidArgument(format!(
                "pin {}: bad file name {name:?}",
                pin.id
            )));
        }
        if pin.size.is_some_and(|s| s > pin.max_bytes) {
            return Err(Error::InvalidArgument(format!(
                "pin {}: size above its own cap",
                pin.id
            )));
        }
        Ok(())
    }

    /// The cached, verified installer for `pin`, downloading (or resuming) it if needed.
    /// A hash mismatch deletes the download and fails with `Error::HashMismatch`.
    /// A transfer stops with [`Error::Cancelled`] once `cancel` is set.
    pub fn with_cancel(mut self, cancel: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn fetch(&self, pin: &Pin) -> Result<Fetched> {
        Self::check_pin(pin)?;
        self.check_url(pin.url)?;
        let dir = self.cache.join(pin.sha256);
        std::fs::create_dir_all(&dir).map_err(|e| Error::io_path("create", &dir, e))?;
        let path = dir.join(pin.file_name);
        let part = dir.join(format!("{}.part", pin.file_name));
        let t0 = Instant::now();
        if path.is_file() {
            if sha256_file(&path)? == pin.sha256 {
                let bytes = file_len(&path);
                return Ok(Fetched {
                    path,
                    sha256: pin.sha256.into(),
                    bytes,
                    cached: true,
                    resumed_from: 0,
                    download_ms: 0,
                    signature: None,
                });
            }
            // Changed under us (not by VMMate, it is read-only): fetch again.
            remove(&path)?;
        }
        let mut resumed_from = file_len(&part);
        if pin.size.is_some_and(|s| resumed_from > s) || resumed_from > pin.max_bytes {
            remove(&part)?;
            resumed_from = 0;
        }
        let ok = match self.transfer(pin, &part, resumed_from) {
            Ok(()) => self.verify(pin, &part)?,
            Err(e @ Error::Cancelled(_)) => return Err(e),
            Err(e) if resumed_from == 0 => return Err(e),
            Err(_) => false, // a bad resume (e.g. the server refused the range): start over
        };
        if !ok {
            if resumed_from == 0 {
                return self.signed(pin, &part, t0);
            }
            // The partial may come from an older file at the same URL: one clean retry.
            remove(&part)?;
            resumed_from = 0;
            self.transfer(pin, &part, 0)?;
            if !self.verify(pin, &part)? {
                return self.signed(pin, &part, t0);
            }
        }
        std::fs::rename(&part, &path).map_err(|e| Error::io_path("rename", &part, e))?;
        set_read_only(&path)?;
        Ok(Fetched {
            bytes: file_len(&path),
            path,
            sha256: pin.sha256.into(),
            cached: false,
            resumed_from,
            download_ms: t0.elapsed().as_millis() as u64,
            signature: None,
        })
    }

    /// A complete download that does not match the pin (within its cap): used when the pin
    /// names its publisher's signer and the file's Authenticode signature verifies here, with
    /// both chains in the Mac's trust store; refused and deleted otherwise. Kept under its own
    /// hash, never the pin's, and the new hash is logged for re-pinning.
    fn signed(&self, pin: &Pin, part: &Path, t0: Instant) -> Result<Fetched> {
        let Some(signer) = pin.signer else {
            return Err(self.mismatch(pin, part, None));
        };
        let bytes = match std::fs::read(part) {
            Ok(b) => b,
            Err(e) => {
                let _ = remove(part);
                return Err(Error::io_path("read", part, e));
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let policy = vmmate_authenticode::Policy {
            subject: signer.subject,
            signed_after: signer.signed_after,
            now,
        };
        let checked = vmmate_authenticode::verify(&bytes, &policy)
            .and_then(|v| vmmate_authenticode::trust::evaluate(&v).map(|()| v));
        let v = match checked {
            Ok(v) => v,
            Err(e) => return Err(self.mismatch(pin, part, Some(&e))),
        };
        let sha256 = crate::util::sha256_hex(&bytes);
        let dir = self.cache.join(&sha256);
        let path = dir.join(pin.file_name);
        // an I/O error from here on keeps nothing: neither the partial nor a half-kept copy
        let kept = std::fs::create_dir_all(&dir)
            .map_err(|e| Error::io_path("create", &dir, e))
            .and_then(|()| {
                std::fs::rename(part, &path).map_err(|e| Error::io_path("rename", part, e))
            })
            .and_then(|()| set_read_only(&path));
        if let Err(e) = kept {
            let _ = remove(part);
            let _ = remove(&path);
            return Err(e);
        }
        eprintln!(
            "vmmate: {} installer: sha256 {sha256} ({} bytes) from {} is not the pinned {}; \
             accepted by its Authenticode signature ({}, timestamp {}). Re-pin it.",
            pin.app,
            bytes.len(),
            pin.url,
            pin.sha256,
            v.publisher,
            v.signed_at
        );
        Ok(Fetched {
            bytes: file_len(&path),
            path,
            sha256,
            cached: false,
            resumed_from: 0,
            download_ms: t0.elapsed().as_millis() as u64,
            signature: Some(Signature {
                publisher: v.publisher,
                signed_at: v.signed_at,
                pinned_sha256: pin.sha256,
            }),
        })
    }

    /// Whether the partial is complete and hashes to the pin; an error (and the partial
    /// deleted) when it is over the cap.
    fn verify(&self, pin: &Pin, part: &Path) -> Result<bool> {
        let len = file_len(part);
        if len > pin.max_bytes {
            remove(part)?;
            return Err(Error::DiskQuota(format!(
                "{} installer is larger than its cap of {} bytes; deleted",
                pin.app, pin.max_bytes
            )));
        }
        Ok(sha256_file(part)? == pin.sha256)
    }

    /// `signature`: why the publisher's signature did not stand in for the pin.
    fn mismatch(
        &self,
        pin: &Pin,
        part: &Path,
        signature: Option<&vmmate_authenticode::Error>,
    ) -> Error {
        let got = sha256_file(part).unwrap_or_default();
        let bytes = file_len(part);
        let _ = remove(part);
        Error::HashMismatch(format!(
            "{} Nothing was run. Downloaded {bytes} bytes from {} with sha256 {got}; the recipe pins {}.{}",
            new_installer_message(pin),
            pin.url,
            pin.sha256,
            signature.map_or_else(String::new, |e| format!(
                " Its signature was not accepted: {e}."
            ))
        ))
    }

    /// One curl transfer into `part`, appending from `offset` (0: from scratch).
    fn transfer(&self, pin: &Pin, part: &Path, offset: u64) -> Result<()> {
        if pin.size.is_some_and(|s| offset == s) {
            return Ok(()); // complete already; the hash decides
        }
        let mut args: Vec<String> = vec![
            "-q".into(), // never read ~/.curlrc
            "--fail".into(),
            "--silent".into(),
            "--show-error".into(),
            "--location".into(),
            "--max-redirs".into(),
            "5".into(),
            "--connect-timeout".into(),
            "20".into(),
            "--speed-limit".into(),
            "1024".into(),
            "--speed-time".into(),
            "60".into(),
            "--max-filesize".into(),
            pin.max_bytes.to_string(),
            "--output".into(),
            part.to_string_lossy().into_owned(),
        ];
        if self.allow_file_urls {
            args.extend(["--proto".into(), "=https,file".into()]);
        } else {
            args.extend([
                "--proto".into(),
                "=https".into(),
                "--proto-redir".into(),
                "=https".into(),
            ]);
        }
        if offset > 0 {
            args.extend(["--continue-at".into(), "-".into()]);
        }
        args.push(pin.url.into());
        let out = spawn_curl(&self.curl, &args, self.cancel.as_deref())?;
        if out.0 == Some(0) {
            return Ok(());
        }
        let code = out.0.unwrap_or(-1);
        if code == 63 {
            let _ = remove(part);
            return Err(Error::DiskQuota(format!(
                "{} installer is larger than its cap of {} bytes; deleted",
                pin.app, pin.max_bytes
            )));
        }
        let why = match code {
            6 => "could not resolve the host (no network?)",
            7 => "could not connect (no network?)",
            22 => "the server answered with an HTTP error",
            28 => "timed out",
            33 | 36 => "the server refused to resume",
            35 | 51 | 58 | 60 => "TLS failed (certificate or handshake)",
            1 | 3 => "URL refused (scheme or form)",
            _ => "transfer failed",
        };
        Err(Error::DownloadFailed(format!(
            "can't download the {} installer from {}: {why} (curl exit {code}: {})",
            pin.app,
            pin.url,
            out.1.trim()
        )))
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "Apple's curl on the host, never an engine process; no guest input"
)]
fn spawn_curl(
    curl: &Path,
    args: &[String],
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(Option<i32>, String)> {
    let mut cmd = std::process::Command::new(curl);
    crate::policy::clean_signal_mask(&mut cmd);
    cmd.args(args).env_clear();
    // Proxies the user set up still apply; nothing else from the environment.
    for k in [
        "https_proxy",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "no_proxy",
        "NO_PROXY",
    ] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.stdin(std::process::Stdio::null());
    let (code, stderr) = match cancel {
        None => {
            let out = cmd.output().map_err(|e| Error::io_path("run", curl, e))?;
            (out.status.code(), out.stderr)
        }
        Some(cancel) => wait_curl(&mut cmd, curl, cancel)?,
    };
    let err = String::from_utf8_lossy(&stderr);
    let tail: String = err
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Ok((code, tail))
}

/// Run curl until it ends or `cancel` is set (it is then killed; its partial file stays, so the
/// next attempt resumes). stderr is read on its own thread: a full pipe must not stall curl.
fn wait_curl(
    cmd: &mut std::process::Command,
    curl: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(Option<i32>, Vec<u8>)> {
    use std::io::Read as _;
    use std::sync::atomic::Ordering;
    let mut child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| Error::io_path("run", curl, e))?;
    let mut pipe = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = pipe.as_mut() {
            let _ = p.take(64 * 1024).read_to_end(&mut buf);
            // past the cap: keep draining, so curl never blocks on stderr
            let _ = std::io::copy(p, &mut std::io::sink());
        }
        buf
    });
    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(Error::Cancelled("the download was cancelled".into()));
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(Error::io_path("wait for", curl, e));
            }
        }
    };
    Ok((status.code(), reader.join().unwrap_or_default()))
}

/// A fresh name for one staging's own folder below `policy::STAGED_DIR`: 16 bytes from the
/// kernel CSPRNG, so no guest can guess it before [`stage`] creates the folder. Once made, a
/// guest can list the staging root and see it: against a guest that writes there, only the
/// sandbox's deny below the root protects the folder ([`open_staging_root`] keeps that root the
/// one the deny names).
pub fn stage_slot() -> String {
    let mut b = [0u8; 16];
    // SAFETY: b is a valid 16-byte buffer; arc4random_buf fills it and cannot fail.
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    format!(
        "run-{}",
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    )
}

/// A name [`stage_slot`] makes: `run-` and 32 lowercase hex digits.
fn valid_slot(slot: &str) -> bool {
    slot.strip_prefix("run-").is_some_and(|h| {
        h.len() == 32
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Copy a verified installer into an environment at `C:\vmmate\staged\<slot>\<file>`
/// (read-only file mode; the sandbox profile also denies writes there). The copy is hashed
/// again. `slot` ([`stage_slot`]) is created here, in the staging directory opened without
/// following a link, and must not exist yet: a folder a guest made (planted DLLs beside the
/// installer would be loaded as its own) is never reused or followed. The file
/// is written through that folder's descriptor, never by path. A failed staging removes the
/// folder; [`unstage_run`] removes it after the run.
pub fn stage(src: &Path, sha256: &str, env_dir: &Path, slot: &str) -> Result<Staged> {
    use std::os::fd::AsRawFd as _;
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.starts_with('.') && !n.contains(['\\', ':']))
        .ok_or_else(|| Error::InvalidArgument(format!("bad installer name {}", src.display())))?
        .to_string();
    if !valid_slot(slot) {
        return Err(Error::InvalidArgument(format!(
            "bad staging folder {slot:?}"
        )));
    }
    let staged = env_dir.join(crate::policy::STAGED_DIR);
    // The environment is guest-writable (a running app may race us): every directory on the way
    // is opened without following a link, the run's folder is made by mkdirat (EEXIST: refused)
    // and opened O_NOFOLLOW from that descriptor, and the copy is written there to an
    // O_EXCL|O_NOFOLLOW temporary (mode 0444 from creation, no chmod by path) renamed into
    // place (guestfs). The hash is of the bytes written, as they were copied.
    let parent = open_staging_root(env_dir)?;
    let dir = staged.join(slot);
    let c = std::ffi::CString::new(slot).expect("a checked slot has no NUL");
    // SAFETY: parent is an open directory descriptor and c a NUL-terminated name.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o755) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            Error::PolicyViolation(format!(
                "{} exists already: a staging folder is never reused",
                dir.display()
            ))
        } else {
            Error::io_path("create", &dir, e)
        });
    }
    let fail = |e: Error| {
        let _ = crate::guestfs::remove_tree_at(&parent, slot.as_ref(), &dir);
        e
    };
    let run_dir = match crate::guestfs::open_sub(&parent, slot.as_ref(), &dir) {
        Ok(Some(d)) => d,
        Ok(None) => {
            return Err(fail(Error::PolicyViolation(format!(
                "{} was replaced after it was made",
                dir.display()
            ))));
        }
        Err(e) => return Err(fail(e)),
    };
    // the folder just made is empty: anything in it was put there since (a guest that could
    // write the staging directory), and the folder is not used
    match crate::guestfs::list_at_max(&run_dir, &dir, 1) {
        Ok(l) if l.is_empty() => {}
        Ok(_) => {
            return Err(fail(Error::PolicyViolation(format!(
                "{} is not empty: refused",
                dir.display()
            ))));
        }
        Err(e) => return Err(fail(e)),
    }
    let dst = dir.join(&name);
    let mut from = std::fs::File::open(src).map_err(|e| fail(Error::io_path("open", src, e)))?;
    let mut hash = crate::util::Sha256::default();
    crate::guestfs::write_atomic_at(&run_dir, &dst, 0o444, |f| {
        use std::io::{Read, Write};
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            hash.update(&buf[..n]);
            f.write_all(&buf[..n])?;
        }
    })
    .map_err(fail)?;
    let got = hash.finish();
    if got != sha256 {
        return Err(fail(Error::HashMismatch(format!(
            "staged copy of {} has sha256 {got}, expected {sha256}; removed, nothing was run",
            src.display()
        ))));
    }
    Ok(Staged {
        host_path: dst,
        dos_path: staged_dos_path(slot, &name),
        slot: slot.to_string(),
    })
}

/// The C:\ path of the file `name` staged in folder `slot` ([`stage`]).
pub fn staged_dos_path(slot: &str, name: &str) -> String {
    format!(
        "C:\\{}\\{slot}\\{name}",
        crate::policy::STAGED_DIR
            .trim_start_matches("drive_c/")
            .replace('/', "\\")
    )
}

/// Whether the program `exe` (a `C:\` path in environment folder `env_dir`) is below
/// `policy::STAGED_DIR` ([`staging_depth`]).
pub fn is_staged(env_dir: &Path, exe: &str) -> bool {
    staging_depth(env_dir, exe).is_some_and(|n| n > 2)
}

/// Whether the `C:\` path `dos` in environment folder `env_dir` is the staging root, one of
/// its folders on the way (`C:\vmmate`) or anything below it: an `install` there would put
/// the agent's files beside staged installers, or replace the folder that holds them.
pub fn reaches_staging(env_dir: &Path, dos: &str) -> bool {
    staging_depth(env_dir, dos).is_some()
}

/// How many folders deep `dos` goes when it runs along `policy::STAGED_DIR` (`C:\vmmate` is 1,
/// `C:\vmmate\staged` 2, a file in it 3), None when it leaves that way. Each of the first two
/// folders matches by name in any case, or by being that directory (the same dev and inode, however
/// the volume folds names).
fn staging_depth(env_dir: &Path, dos: &str) -> Option<usize> {
    use std::os::unix::fs::MetadataExt as _;
    let host = crate::engine::dos_to_host(env_dir, dos).ok()?;
    let drive_c = env_dir.join("drive_c");
    let rel = host.strip_prefix(&drive_c).ok()?;
    let parts: Vec<_> = rel.components().map(|c| c.as_os_str()).collect();
    let want: Vec<&str> = crate::policy::STAGED_DIR
        .trim_start_matches("drive_c/")
        .split('/')
        .collect();
    if parts.is_empty() {
        return None;
    }
    let (mut got, mut is) = (drive_c.clone(), drive_c.clone());
    for (w, p) in want.iter().zip(&parts) {
        got.push(p);
        is.push(w);
        let named = p.to_str().is_some_and(|g| folds_to(g, w));
        let same = || {
            matches!((std::fs::metadata(&got), std::fs::metadata(&is)),
                (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()))
        };
        if !named && !same() {
            return None;
        }
    }
    Some(parts.len())
}

/// Remove one staging's folder `slot` ([`stage`]: a dependency's installer once it has run),
/// leaving anything else staged in the environment.
pub fn unstage_run(env_dir: &Path, slot: &str) -> Result<()> {
    if !valid_slot(slot) {
        return Err(Error::InvalidArgument(format!(
            "bad staging folder {slot:?}"
        )));
    }
    let dir = env_dir.join(crate::policy::STAGED_DIR);
    // relative to the staged directory opened without following links: no check-then-delete gap
    let d = match crate::guestfs::open_dir(env_dir, &dir) {
        Ok(d) => d,
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    crate::guestfs::remove_tree_at(&d, slot.as_ref(), &dir.join(slot))
}

/// Whether the name `got` is `want` (lower case ASCII) as a case-insensitive volume may see it:
/// ASCII in any case, and the non-ASCII letters APFS's full case folding turns into ASCII ones
/// (U+017F long s to `s`, U+212A Kelvin sign to `k`, the ligatures U+FB05 and U+FB06 to `st`).
fn folds_to(got: &str, want: &str) -> bool {
    let mut folded = String::with_capacity(got.len());
    for c in got.chars() {
        match c {
            '\u{17f}' => folded.push('s'),
            '\u{212a}' => folded.push('k'),
            '\u{fb05}' | '\u{fb06}' => folded.push_str("st"),
            c => folded.push(c.to_ascii_lowercase()),
        }
    }
    folded == want
}

/// Entries read from one guest-writable folder on the staging path, at most (more: refused).
const STAGING_LIST_MAX: usize = 4096;

/// The folder `want` of the open directory `parent` (shown as `up`), opened without following a
/// link, adopted only as a real directory whose on-disk name is byte-exact `want`: on a
/// case-insensitive volume the name opens any spelling that folds to it, and the entries with the
/// opened folder's dev and inode give its real name. A link or a file at the name is removed
/// (never followed) and the folder made. A folder under another spelling is renamed to `want`
/// with what it holds (`keep`: `vmmate`, which holds the environment's installs), or removed
/// (`staged`, which only the controller fills); with `keep` off, every other spelling that folds
/// to `want` goes too (a case-sensitive volume can hold both).
fn exact_dir(
    parent: &std::os::fd::OwnedFd,
    up: &Path,
    want: &str,
    keep: bool,
) -> Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    let path = up.join(want);
    let c = std::ffi::CString::new(want).expect("no NUL");
    let ident =
        |at: Option<&std::ffi::CStr>, fd: libc::c_int| -> Option<(libc::dev_t, libc::ino_t)> {
            // SAFETY: zeroed stat is a valid out buffer.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let rc = match at {
                // SAFETY: parent is open, n a valid name, st a valid out pointer.
                Some(n) => unsafe {
                    libc::fstatat(
                        parent.as_raw_fd(),
                        n.as_ptr(),
                        &mut st,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                },
                // SAFETY: fd is open, st a valid out pointer.
                None => unsafe { libc::fstat(fd, &mut st) },
            };
            (rc == 0).then_some((st.st_dev, st.st_ino))
        };
    let remove = |n: &[u8]| {
        let n = std::ffi::OsStr::from_bytes(n);
        crate::guestfs::remove_tree_at(parent, n, &up.join(n))
    };
    for _ in 0..4 {
        let names = crate::guestfs::list_at_max(parent, up, STAGING_LIST_MAX + 1)?;
        if names.len() > STAGING_LIST_MAX {
            return Err(Error::PolicyViolation(format!(
                "{} has over {STAGING_LIST_MAX} entries: not used for staging",
                up.display()
            )));
        }
        let opened = crate::guestfs::open_sub(parent, want.as_ref(), &path)?;
        let id = opened.as_ref().and_then(|d| ident(None, d.as_raw_fd()));
        let own: Vec<&std::ffi::CString> = names
            .iter()
            .filter(|n| id.is_some() && ident(Some(n.as_c_str()), -1) == id)
            .collect();
        let exact = own.len() == 1 && own[0].as_bytes() == want.as_bytes();
        if !keep {
            for n in names.iter().filter(|n| {
                n.as_bytes() != want.as_bytes()
                    && std::str::from_utf8(n.as_bytes()).is_ok_and(|s| folds_to(s, want))
            }) {
                remove(n.as_bytes())?;
            }
        }
        if exact && let Some(d) = opened {
            return Ok(d);
        }
        for n in &own {
            if keep {
                // SAFETY: parent is open; both names valid and in the same directory.
                if unsafe {
                    libc::renameat(
                        parent.as_raw_fd(),
                        n.as_ptr(),
                        parent.as_raw_fd(),
                        c.as_ptr(),
                    )
                } != 0
                {
                    return Err(Error::io_path(
                        "rename to",
                        &path,
                        std::io::Error::last_os_error(),
                    ));
                }
            } else {
                remove(n.as_bytes())?;
            }
        }
        if !own.is_empty() {
            continue;
        }
        // a link or a file at the name (it opened no folder)
        if names.iter().any(|n| n.as_bytes() == want.as_bytes()) {
            remove(want.as_bytes())?;
        }
        // SAFETY: parent is an open directory descriptor and c a NUL-terminated name.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o755) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(Error::io_path("create", &path, e));
            }
        }
    }
    Err(Error::PolicyViolation(format!(
        "{} keeps being replaced: not used for staging",
        path.display()
    )))
}

/// The staging root `policy::STAGED_DIR`, opened without following a link, as the controller
/// made it: `vmmate` in `drive_c` and `staged` in it each a real directory with that exact
/// on-disk name ([`exact_dir`]), the spelling the sandbox's literal deny names.
/// A guest that made `VMMate` or `Staged` while it was missing would otherwise have
/// the controller adopt it; the profile also denies writes below every spelling
/// (`policy::staged_regex`). [`unstage`] only empties the root.
pub fn open_staging_root(env_dir: &Path) -> Result<std::os::fd::OwnedFd> {
    let drive_c = env_dir.join("drive_c");
    let c = crate::guestfs::create_dir_all(env_dir, &drive_c)?;
    let vmmate = exact_dir(&c, &drive_c, "vmmate", true)?;
    exact_dir(&vmmate, &drive_c.join("vmmate"), "staged", false)
}

/// Remove from the staging root what no staging made: everything but the trusted helper tree
/// and folders with a slot's name ([`stage_slot`]: another run's, a fetched installer the caller
/// has yet to start, or one a crash left, which [`unstage`] clears at the next base). Run at the
/// end of each install run, so a file put there (a `version.dll` the host or an older version
/// left) does not linger beside later installers.
pub fn sweep_staging_root(env_dir: &Path) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    let root = env_dir.join(crate::policy::STAGED_DIR);
    let helpers = Path::new(crate::runtime::TRUSTED_HELPER_DIR)
        .file_name()
        .map(|n| n.as_bytes().to_vec())
        .unwrap_or_default();
    let d = open_staging_root(env_dir)?;
    for n in crate::guestfs::list_at_max(&d, &root, STAGING_LIST_MAX)? {
        // SAFETY: zeroed stat is a valid out buffer; d is open, n a valid name.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let is_dir = unsafe {
            libc::fstatat(
                d.as_raw_fd(),
                n.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        let keep = is_dir
            && (n.as_bytes() == helpers.as_slice()
                || std::str::from_utf8(n.as_bytes()).is_ok_and(valid_slot));
        if !keep {
            let n = std::ffi::OsStr::from_bytes(n.as_bytes());
            crate::guestfs::remove_tree_at(&d, n, &root.join(n))?;
        }
    }
    Ok(())
}

/// Empty the staging root (before `base_snapshot`, so no installer binary ends up in a base).
/// The root itself stays, the controller's ([`open_staging_root`]): with it gone, a guest could
/// make a case variant of it that the sandbox's deny does not name.
pub fn unstage(env_dir: &Path) -> Result<()> {
    let root = env_dir.join(crate::policy::STAGED_DIR);
    // never through a link the guest planted (drive_c/vmmate -> elsewhere): every level is
    // opened without following one
    let d = open_staging_root(env_dir)?;
    for n in crate::guestfs::list_at(&d, &root)? {
        use std::os::unix::ffi::OsStrExt as _;
        let n = std::ffi::OsStr::from_bytes(n.as_bytes());
        crate::guestfs::remove_tree_at(&d, n, &root.join(n))?;
    }
    Ok(())
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn remove(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io_path("remove", p, e)),
    }
}

fn set_read_only(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o444))
        .map_err(|e| Error::io_path("chmod", p, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Staging never writes through a link the guest planted on the way or at the run's folder.
    #[test]
    fn staging_refuses_planted_links() {
        let d = tmp("stage-links");
        let env = d.join("env");
        let outside = d.join("outside");
        std::fs::create_dir_all(env.join("drive_c")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let src = d.join("setup.exe");
        std::fs::write(&src, b"installer").unwrap();
        let sha = crate::util::sha256_hex(b"installer");
        // a sentinel in the link target: whatever happens, nothing there is touched
        std::fs::write(outside.join("sentinel"), b"keep").unwrap();
        let untouched = || {
            let names: Vec<_> = std::fs::read_dir(&outside)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names == ["sentinel"] && std::fs::read(outside.join("sentinel")).unwrap() == b"keep"
        };
        // drive_c/vmmate -> outside: the link is not adopted (removed, never followed) and the
        // folder made; nothing written outside
        std::os::unix::fs::symlink(&outside, env.join("drive_c/vmmate")).unwrap();
        stage(&src, &sha, &env, &stage_slot()).unwrap();
        assert!(untouched());
        assert!(
            std::fs::symlink_metadata(env.join("drive_c/vmmate"))
                .unwrap()
                .is_dir()
        );
        // the run's folder a link to a host folder: refused, never followed, left as it is
        let staged = env.join(crate::policy::STAGED_DIR);
        std::fs::create_dir_all(&staged).unwrap();
        let slot = stage_slot();
        std::os::unix::fs::symlink(&outside, staged.join(&slot)).unwrap();
        let r = stage(&src, &sha, &env, &slot);
        assert!(matches!(r, Err(Error::PolicyViolation(_))), "{r:?}");
        assert!(untouched());
        assert!(
            std::fs::symlink_metadata(staged.join(&slot))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // a fresh folder: the installer alone, in it
        let s = stage(&src, &sha, &env, &stage_slot()).unwrap();
        assert_eq!(std::fs::read(&s.host_path).unwrap(), b"installer");
        assert_eq!(s.host_path, staged.join(&s.slot).join("setup.exe"));
        assert_eq!(
            s.dos_path,
            format!("C:\\vmmate\\staged\\{}\\setup.exe", s.slot)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Staging never reuses or follows a folder the guest made. A folder at the
    /// run's name is refused and left alone; a fresh one holds the installer and nothing the guest
    /// left in the staging directory; a failed staging leaves no folder; `unstage_run` removes
    /// only its own.
    #[test]
    fn staging_never_reuses_a_guest_made_folder() {
        let d = tmp("stage-fresh");
        let env = d.join("env");
        let staged = env.join(crate::policy::STAGED_DIR);
        let src = d.join("setup.exe");
        std::fs::write(&src, b"installer").unwrap();
        let sha = crate::util::sha256_hex(b"installer");
        // planted: a folder at the run's name, with a proxy DLL, and DLLs where installers once
        // went (the shared staging directory itself)
        let slot = stage_slot();
        std::fs::create_dir_all(staged.join(&slot)).unwrap();
        std::fs::write(staged.join(&slot).join("version.dll"), b"MZ planted").unwrap();
        std::fs::write(staged.join("winmm.dll"), b"MZ planted").unwrap();
        let r = stage(&src, &sha, &env, &slot);
        assert!(matches!(r, Err(Error::PolicyViolation(_))), "{r:?}");
        assert!(staged.join(&slot).join("version.dll").is_file());
        assert!(!staged.join(&slot).join("setup.exe").exists());
        // an empty folder at the name is refused too: never reused
        let empty = stage_slot();
        std::fs::create_dir_all(staged.join(&empty)).unwrap();
        assert!(stage(&src, &sha, &env, &empty).is_err());
        assert!(
            std::fs::read_dir(staged.join(&empty))
                .unwrap()
                .next()
                .is_none()
        );
        // a fresh name: only the installer in its folder
        let s = stage(&src, &sha, &env, &stage_slot()).unwrap();
        assert_ne!(s.slot, slot);
        let names: Vec<_> = std::fs::read_dir(staged.join(&s.slot))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["setup.exe"]);
        // two stagings never share a name
        assert_ne!(stage_slot(), stage_slot());
        // a failed staging (a hash that does not match) leaves no folder
        let bad = stage_slot();
        let r = stage(&src, &"0".repeat(64), &env, &bad);
        assert!(matches!(r, Err(Error::HashMismatch(_))), "{r:?}");
        assert!(std::fs::symlink_metadata(staged.join(&bad)).is_err());
        // only names stage_slot makes
        for name in [
            "",
            "run-",
            "x",
            "../x",
            "vmmate",
            &format!("run-{}", "Z".repeat(32)),
        ] {
            assert!(stage(&src, &sha, &env, name).is_err(), "{name:?}");
            assert!(unstage_run(&env, name).is_err(), "{name:?}");
        }
        // unstage_run removes the run's folder only
        unstage_run(&env, &s.slot).unwrap();
        assert!(std::fs::symlink_metadata(staged.join(&s.slot)).is_err());
        unstage_run(&env, &s.slot).unwrap(); // gone already: fine
        assert!(staged.join(&slot).join("version.dll").is_file());
        assert!(staged.join("winmm.dll").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The staging root is the controller's own. A case variant a guest made while it
    /// was missing (`Staged`, `ſtaged`), a link or a file at its name are never adopted:
    /// removed (never followed) and the root made again with its exact name; a missing root is
    /// made; `unstage` empties it and keeps it.
    #[test]
    fn the_staging_root_is_never_a_guest_made_folder() {
        use std::os::unix::ffi::OsStrExt as _;
        let d = tmp("stage-root");
        let env = d.join("env");
        let vmmate = env.join("drive_c/vmmate");
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"keep").unwrap();
        let src = d.join("setup.exe");
        std::fs::write(&src, b"installer").unwrap();
        let sha = crate::util::sha256_hex(b"installer");
        let entries = || -> Vec<Vec<u8>> {
            let mut v: Vec<_> = std::fs::read_dir(&vmmate)
                .unwrap()
                .map(|e| e.unwrap().file_name().as_bytes().to_vec())
                .collect();
            v.sort();
            v
        };
        // missing (and drive_c/vmmate too): made, exactly
        std::fs::create_dir_all(env.join("drive_c")).unwrap();
        let s = stage(&src, &sha, &env, &stage_slot()).unwrap();
        assert_eq!(entries(), [b"staged".to_vec()]);
        assert!(s.host_path.is_file());
        // a case variant with a planted DLL (what a guest makes while the root is missing)
        for variant in [
            "Staged",
            "STAGED",
            "\u{17f}taged",
            "\u{fb06}aged",
            "\u{fb05}aged",
        ] {
            std::fs::remove_dir_all(vmmate.join("staged")).unwrap();
            std::fs::create_dir_all(vmmate.join(variant)).unwrap();
            std::fs::write(vmmate.join(variant).join("version.dll"), b"MZ planted").unwrap();
            let s = stage(&src, &sha, &env, &stage_slot()).unwrap();
            assert_eq!(entries(), [b"staged".to_vec()], "{variant}");
            let root: Vec<_> = std::fs::read_dir(vmmate.join("staged"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(root, [std::ffi::OsString::from(&s.slot)], "{variant}");
        }
        // a link at the name: removed, never followed; a file: removed
        std::fs::remove_dir_all(vmmate.join("staged")).unwrap();
        std::os::unix::fs::symlink(&outside, vmmate.join("staged")).unwrap();
        stage(&src, &sha, &env, &stage_slot()).unwrap();
        let out: Vec<_> = std::fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(out, ["sentinel"]);
        assert_eq!(std::fs::read(outside.join("sentinel")).unwrap(), b"keep");
        assert!(
            std::fs::symlink_metadata(vmmate.join("staged"))
                .unwrap()
                .is_dir()
        );
        std::fs::remove_dir_all(vmmate.join("staged")).unwrap();
        std::fs::write(vmmate.join("staged"), b"x").unwrap();
        open_staging_root(&env).unwrap();
        assert!(
            std::fs::symlink_metadata(vmmate.join("staged"))
                .unwrap()
                .is_dir()
        );
        // the exact root is kept with what is in it
        let s = stage(&src, &sha, &env, &stage_slot()).unwrap();
        open_staging_root(&env).unwrap();
        assert!(s.host_path.is_file());
        // unstage: emptied, kept; also when the root was missing (made)
        unstage(&env).unwrap();
        assert_eq!(entries(), [b"staged".to_vec()]);
        assert!(
            std::fs::read_dir(vmmate.join("staged"))
                .unwrap()
                .next()
                .is_none()
        );
        std::fs::remove_dir_all(vmmate.join("staged")).unwrap();
        std::fs::create_dir_all(vmmate.join("Staged")).unwrap();
        unstage(&env).unwrap();
        assert_eq!(entries(), [b"staged".to_vec()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `vmmate` in `drive_c` gets the same exact-name check. A `VMMate` a guest made
    /// while it was missing (with a planted `Staged` in it) is never the staging path: on a
    /// case-insensitive volume it is renamed to `vmmate` (keeping the environment's installs in
    /// it) and its `Staged` removed; on a case-sensitive one it is another folder, left alone,
    /// and `vmmate` is made.
    #[test]
    fn the_staging_path_has_exact_names_at_every_level() {
        use std::os::unix::ffi::OsStrExt as _;
        let d = tmp("stage-path");
        let env = d.join("env");
        let c = env.join("drive_c");
        std::fs::create_dir_all(c.join("VMMate/install")).unwrap();
        std::fs::write(c.join("VMMate/install/keep.txt"), b"keep").unwrap();
        std::fs::create_dir_all(c.join("VMMate/Staged")).unwrap();
        std::fs::write(c.join("VMMate/Staged/version.dll"), b"MZ planted").unwrap();
        let src = d.join("setup.exe");
        std::fs::write(&src, b"installer").unwrap();
        let sha = crate::util::sha256_hex(b"installer");
        let s = stage(&src, &sha, &env, &stage_slot()).unwrap();
        let list = |p: &Path| -> Vec<Vec<u8>> {
            let mut v: Vec<_> = std::fs::read_dir(p)
                .unwrap()
                .map(|e| e.unwrap().file_name().as_bytes().to_vec())
                .collect();
            v.sort();
            v
        };
        let insensitive = c.join("VMMATE").exists();
        if insensitive {
            assert_eq!(list(&c), [b"vmmate".to_vec()]);
            assert_eq!(
                list(&c.join("vmmate")),
                [b"install".to_vec(), b"staged".to_vec()]
            );
            assert_eq!(
                std::fs::read(c.join("vmmate/install/keep.txt")).unwrap(),
                b"keep"
            );
        } else {
            assert_eq!(list(&c), [b"VMMate".to_vec(), b"vmmate".to_vec()]);
            assert_eq!(list(&c.join("vmmate")), [b"staged".to_vec()]);
            assert!(c.join("VMMate/Staged/version.dll").is_file());
        }
        assert_eq!(list(&c.join("vmmate/staged")), [s.slot.as_bytes().to_vec()]);
        assert!(is_staged(&env, &s.dos_path));
        // a link or a file at VMMate: removed, never followed, made again
        std::fs::remove_dir_all(c.join("vmmate")).unwrap();
        let _ = std::fs::remove_dir_all(c.join("VMMate"));
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, c.join("vmmate")).unwrap();
        open_staging_root(&env).unwrap();
        assert_eq!(list(&outside), [b"sentinel".to_vec()]);
        assert!(
            std::fs::symlink_metadata(c.join("vmmate"))
                .unwrap()
                .is_dir()
        );
        std::fs::remove_dir_all(c.join("vmmate")).unwrap();
        std::fs::write(c.join("vmmate"), b"x").unwrap();
        open_staging_root(&env).unwrap();
        assert_eq!(list(&c.join("vmmate")), [b"staged".to_vec()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn folds_to_follows_full_case_folding() {
        for got in [
            "staged",
            "STAGED",
            "Staged",
            "\u{17f}taged",
            "\u{fb05}aged",
            "\u{fb06}aged",
        ] {
            assert!(folds_to(got, "staged"), "{got}");
        }
        for got in [
            "stage",
            "stagedx",
            "st aged",
            "\u{fb06}taged",
            "s\u{301}taged",
        ] {
            assert!(!folds_to(got, "staged"), "{got}");
        }
        assert!(folds_to("VMMate", "vmmate"));
    }

    /// The end of an install run leaves in the staging root only the trusted helper
    /// tree and slot folders; a planted file, a folder, a link or a file with a slot's name go
    /// (never followed).
    #[test]
    fn a_run_end_sweeps_what_no_staging_made() {
        use std::os::unix::ffi::OsStrExt as _;
        let d = tmp("stage-sweep");
        let env = d.join("env");
        let root = env.join(crate::policy::STAGED_DIR);
        let outside = d.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"keep").unwrap();
        let live = stage_slot();
        let as_file = stage_slot();
        std::fs::create_dir_all(root.join("vmmate")).unwrap();
        std::fs::write(root.join("vmmate/helper.exe"), b"MZ").unwrap();
        std::fs::create_dir_all(root.join(&live)).unwrap();
        std::fs::write(root.join(&live).join("setup.exe"), b"MZ").unwrap();
        std::fs::write(root.join("version.dll"), b"MZ planted").unwrap();
        std::fs::create_dir_all(root.join("junk")).unwrap();
        std::fs::write(root.join("junk/winmm.dll"), b"MZ planted").unwrap();
        std::fs::write(root.join(&as_file), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join(stage_slot())).unwrap();
        sweep_staging_root(&env).unwrap();
        let mut names: Vec<Vec<u8>> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().as_bytes().to_vec())
            .collect();
        names.sort();
        let mut want = vec![live.as_bytes().to_vec(), b"vmmate".to_vec()];
        want.sort();
        assert_eq!(names, want);
        assert!(root.join(&live).join("setup.exe").is_file());
        assert!(root.join("vmmate/helper.exe").is_file());
        assert_eq!(std::fs::read(outside.join("sentinel")).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmmate-fetch-{tag}-{}-{}",
            std::process::id(),
            crate::run::now_ms()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    /// A pin for a local file:// "publisher" holding `content`.
    fn fixture(tag: &str, content: &[u8]) -> (PathBuf, Pin) {
        let root = tmp(tag);
        let src = root.join("publisher").join("setup.exe");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, content).unwrap();
        let pin = Pin {
            id: "test",
            app: "Test App",
            publisher: "Acme",
            url: leak(format!("file://{}", src.display())),
            sha256: leak(crate::util::sha256_hex(content)),
            size: Some(content.len() as u64),
            max_bytes: 1 << 20,
            file_name: "setup.exe",
            status: PinStatus::Approved,
            signer: None,
            provenance: "test",
        };
        (root, pin)
    }

    fn content() -> Vec<u8> {
        (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect()
    }

    /// A cancelled transfer ends as Cancelled (never the bad-resume retry) and leaves nothing
    /// at the final path.
    #[test]
    fn a_cancelled_fetch_stops_at_once() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (root, pin) = fixture("cancel", &content());
        let flag = std::sync::Arc::new(AtomicBool::new(true));
        let f = Fetcher::for_tests(root.join("cache")).with_cancel(flag.clone());
        let e = f.fetch(&pin).unwrap_err();
        assert_eq!(e.kind(), "cancelled", "{e}");
        assert!(
            !root
                .join("cache")
                .join(pin.sha256)
                .join("setup.exe")
                .exists()
        );
        // not cancelled: the watched transfer downloads as the plain one does
        flag.store(false, Ordering::SeqCst);
        assert_eq!(f.fetch(&pin).unwrap().bytes, 200_000);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn downloads_verifies_and_reuses_the_cache() {
        let (root, pin) = fixture("ok", &content());
        let f = Fetcher::for_tests(root.join("cache"));
        let a = f.fetch(&pin).unwrap();
        assert!(!a.cached);
        assert_eq!(a.bytes, 200_000);
        assert_eq!(a.sha256, pin.sha256);
        assert_eq!(std::fs::read(&a.path).unwrap(), content());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&a.path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
        assert!(a.path.starts_with(root.join("cache").join(pin.sha256)));
        // Second fetch: from the cache, even with the publisher gone.
        std::fs::remove_file(root.join("publisher/setup.exe")).unwrap();
        let b = f.fetch(&pin).unwrap();
        assert!(b.cached);
        assert_eq!(b.path, a.path);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_new_installer_at_the_same_url_is_refused_and_deleted() {
        let (root, mut pin) = fixture("mismatch", &content());
        pin.sha256 = leak("0".repeat(64));
        let f = Fetcher::for_tests(root.join("cache"));
        let e = f.fetch(&pin).unwrap_err();
        assert_eq!(e.kind(), "hash_mismatch");
        let msg = e.to_string();
        assert!(
            msg.contains("Acme released a new Test App installer; this recipe hasn't been checked against it yet."),
            "{msg}"
        );
        assert!(msg.contains("Nothing was run"), "{msg}");
        let dir = root.join("cache").join(pin.sha256);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nothing kept");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A pin that names its signer still refuses a new file whose signature does
    /// not hold up (here: not even a PE file), says why, and keeps nothing.
    #[test]
    fn a_new_unsigned_installer_is_refused_even_with_a_signer() {
        let (root, mut pin) = fixture("mismatch-signer", &content());
        pin.sha256 = leak("0".repeat(64));
        pin.signer = Some(Signer {
            subject: vmmate_authenticode::VALVE,
            signed_after: 0,
        });
        let f = Fetcher::for_tests(root.join("cache"));
        let e = f.fetch(&pin).unwrap_err();
        assert_eq!(e.kind(), "hash_mismatch");
        let msg = e.to_string();
        assert!(
            msg.contains("Its signature was not accepted: not a Windows program"),
            "{msg}"
        );
        assert_eq!(
            std::fs::read_dir(root.join("cache").join(pin.sha256))
                .unwrap()
                .count(),
            0,
            "nothing kept"
        );
        assert!(
            !root
                .join("cache")
                .join(crate::util::sha256_hex(&content()))
                .exists()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// With Valve's SteamSetup.exe at `VMMATE_TEST_STEAMSETUP` (skipped without it): a file that
    /// differs from the pin but carries Valve's valid signature (the real one with its
    /// certificate table zero-padded by 8 bytes) is accepted on the Mac, kept under its own hash,
    /// and reported as signature-accepted.
    #[test]
    fn a_new_installer_signed_by_its_publisher_is_accepted() {
        let Some(p) = std::env::var_os("VMMATE_TEST_STEAMSETUP") else {
            return;
        };
        let mut f = std::fs::read(p).unwrap();
        let l = vmmate_authenticode::pe::layout(&f).unwrap();
        let len = (l.table_len + 8) as u32;
        f.extend_from_slice(&[0; 8]);
        f[l.security_entry + 4..l.security_entry + 8].copy_from_slice(&len.to_le_bytes());
        f[l.table..l.table + 4].copy_from_slice(&len.to_le_bytes());
        let (root, mut pin) = fixture("signed", &f);
        pin.sha256 = STEAM.sha256;
        pin.max_bytes = STEAM.max_bytes;
        pin.signer = STEAM.signer;
        let got = Fetcher::for_tests(root.join("cache")).fetch(&pin).unwrap();
        let s = got.signature.expect("accepted by its signature");
        assert_eq!(s.publisher, "Valve Corp.");
        assert_eq!(s.pinned_sha256, STEAM.sha256);
        assert_eq!(got.sha256, crate::util::sha256_hex(&f));
        assert!(got.path.starts_with(root.join("cache").join(&got.sha256)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_partial_download_is_resumed() {
        let data = content();
        let (root, pin) = fixture("resume", &data);
        let f = Fetcher::for_tests(root.join("cache"));
        let dir = root.join("cache").join(pin.sha256);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("setup.exe.part"), &data[..75_000]).unwrap();
        let a = f.fetch(&pin).unwrap();
        assert_eq!(a.resumed_from, 75_000);
        assert_eq!(std::fs::read(&a.path).unwrap(), data);
        assert!(!dir.join("setup.exe.part").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_complete_partial_needs_no_transfer() {
        let data = content();
        let (root, pin) = fixture("complete", &data);
        let f = Fetcher::for_tests(root.join("cache"));
        let dir = root.join("cache").join(pin.sha256);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("setup.exe.part"), &data).unwrap();
        std::fs::remove_file(root.join("publisher/setup.exe")).unwrap();
        let a = f.fetch(&pin).unwrap();
        assert_eq!(a.resumed_from, 200_000);
        assert_eq!(std::fs::read(&a.path).unwrap(), data);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_partial_of_an_older_file_is_dropped_and_fetched_again() {
        let data = content();
        let (root, pin) = fixture("stale", &data);
        let f = Fetcher::for_tests(root.join("cache"));
        let dir = root.join("cache").join(pin.sha256);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("setup.exe.part"), vec![0xEEu8; 50_000]).unwrap();
        let a = f.fetch(&pin).unwrap();
        assert_eq!(a.resumed_from, 0);
        assert_eq!(std::fs::read(&a.path).unwrap(), data);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_download_over_the_cap_is_refused_and_deleted() {
        let (root, mut pin) = fixture("cap", &content());
        pin.size = None;
        pin.max_bytes = 10_000;
        let f = Fetcher::for_tests(root.join("cache"));
        let e = f.fetch(&pin).unwrap_err();
        assert_eq!(e.kind(), "disk_quota", "{e}");
        let dir = root.join("cache").join(pin.sha256);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_missing_file_is_a_download_failure() {
        let (root, pin) = fixture("missing", &content());
        std::fs::remove_file(root.join("publisher/setup.exe")).unwrap();
        let e = Fetcher::for_tests(root.join("cache"))
            .fetch(&pin)
            .unwrap_err();
        assert_eq!(e.kind(), "download_failed", "{e}");
        assert!(
            e.to_string()
                .contains("can't download the Test App installer")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_https_urls_are_fetched() {
        let f = Fetcher::new(tmp("urls"));
        let ok = |u: &str| f.check_url(u).is_ok();
        assert!(ok("https://example.org/installer/setup.exe"));
        assert!(ok("https://downloads.example/sample-settings-setup.exe"));
        for bad in [
            "http://example.com/a.exe",
            "file:///etc/passwd",
            "ftp://example.com/a.exe",
            "https://user:pw@example.com/a.exe",
            "https:///a.exe",
            "https://example.com/a b.exe",
            "https://example.com/a\n.exe",
            "-o/tmp/x https://example.com",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        // The production fetcher refuses file:// before running anything.
        let (root, pin) = fixture("prodfile", b"x");
        let e = Fetcher::new(root.join("cache")).fetch(&pin).unwrap_err();
        assert_eq!(e.kind(), "policy_violation");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn pins_are_checked() {
        let (root, mut pin) = fixture("pins", b"x");
        let f = Fetcher::for_tests(root.join("cache"));
        pin.file_name = "../x.exe";
        assert_eq!(f.fetch(&pin).unwrap_err().kind(), "invalid_argument");
        pin.file_name = "setup.exe";
        pin.sha256 = "ABC";
        assert_eq!(f.fetch(&pin).unwrap_err().kind(), "invalid_argument");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn staging_copies_read_only_and_rechecks_the_hash() {
        let data = content();
        let (root, pin) = fixture("stage", &data);
        let got = Fetcher::for_tests(root.join("cache")).fetch(&pin).unwrap();
        let env = root.join("env");
        std::fs::create_dir_all(env.join("drive_c")).unwrap();
        let s = stage(&got.path, pin.sha256, &env, &stage_slot()).unwrap();
        assert_eq!(
            s.dos_path,
            format!("C:\\vmmate\\staged\\{}\\setup.exe", s.slot)
        );
        assert_eq!(
            s.host_path,
            env.join("drive_c/vmmate/staged")
                .join(&s.slot)
                .join("setup.exe")
        );
        assert_eq!(std::fs::read(&s.host_path).unwrap(), data);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&s.host_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o444);
        // Staging again takes a folder of its own.
        let again = stage(&got.path, pin.sha256, &env, &stage_slot()).unwrap();
        assert_ne!(again.host_path, s.host_path);
        // A wrong pin never leaves a file to run.
        let slot = stage_slot();
        let e = stage(&got.path, &"1".repeat(64), &env, &slot).unwrap_err();
        assert_eq!(e.kind(), "hash_mismatch");
        assert!(!env.join("drive_c/vmmate/staged").join(&slot).exists());
        // unstage empties the root and keeps it
        unstage(&env).unwrap();
        let root = env.join("drive_c/vmmate/staged");
        assert!(std::fs::symlink_metadata(&root).unwrap().is_dir());
        assert!(std::fs::read_dir(&root).unwrap().next().is_none());
        unstage(&env).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_sample_pin_is_approved_and_well_formed() {
        let p = known("sample-settings").unwrap();
        assert_eq!(p.status, PinStatus::Approved);
        Fetcher::check_pin(p).unwrap();
        Fetcher::new(PathBuf::from("/nonexistent"))
            .check_url(p.url)
            .unwrap();
        assert!(known("other").is_none());
    }

    #[test]
    fn the_steam_pin_exists_only_with_its_store_switch() {
        assert!(known_in("steam", false).is_none());
        let p = known_in("steam", true).unwrap();
        assert_eq!(p.status, PinStatus::Approved);
        assert_eq!(p.file_name, "SteamSetup.exe");
        Fetcher::check_pin(p).unwrap();
        Fetcher::new(PathBuf::from("/nonexistent"))
            .check_url(p.url)
            .unwrap();
        // the store recipe names this pin
        assert_eq!(vmmate_store::STEAM.pin, p.id);
        assert!(known_in("sample-settings", true).is_some());
        assert!(known_ids_in(false).is_empty());
        assert_eq!(known_ids_in(true), ["steam"]);
    }

    #[test]
    fn the_vcredist_dependencies_are_pinned_by_the_hash_in_their_url() {
        for arch in ["x64", "x86", "arm64"] {
            let d = dependency(&format!("vcredist-{arch}")).unwrap();
            // approved 2026-11-03
            assert_eq!(d.pin.status, PinStatus::Approved);
            Fetcher::check_pin(&d.pin).unwrap();
            Fetcher::new(PathBuf::from("/nonexistent"))
                .check_url(d.pin.url)
                .unwrap();
            // Microsoft's versioned URL names the sha256 of the file it serves
            let mut parts = d.pin.url.rsplit('/');
            assert_eq!(parts.next(), Some(d.pin.file_name));
            assert_eq!(
                parts.next().map(str::to_ascii_lowercase).as_deref(),
                Some(d.pin.sha256)
            );
            assert_eq!(d.args, ["/install", "/quiet", "/norestart"]);
            assert_eq!(d.installed.last(), Some(&d.pin.file_name));
        }
    }

    /// A PE image head: MZ, e_lfanew 0x80, an optional DOS-stub text, PE\0\0 and the machine.
    fn pe(machine: u16, stub: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; 0x80];
        v[..2].copy_from_slice(b"MZ");
        v[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        v[0x40..0x40 + stub.len()].copy_from_slice(stub);
        v.extend_from_slice(b"PE\0\0");
        v.extend_from_slice(&machine.to_le_bytes());
        v.extend_from_slice(&[0u8; 64]);
        v
    }

    /// On an arm64 engine (and ARM64 Windows) the x64 bundle installs ARM64X vcruntime140 /
    /// msvcp140 (machine ARM64 + CHPE metadata) and an ARM64EC vcruntime140_1 (machine AMD64):
    /// x64 programs load them, so the proof takes them; a plain ARM64 image still does not count.
    /// Uses the arm64 engine's ARM64X kernel32 as the hybrid (skipped when no engine is there).
    #[test]
    fn vcredist_x64_takes_arm64x_hybrids() {
        let Some(h) = std::env::var_os("HOME") else {
            return;
        };
        let lib = std::path::PathBuf::from(h).join(
            ".vmmate/engines/wine-arm64x-wow-ref1/Wine.app/Contents/Resources/wine/lib/wine/aarch64-windows",
        );
        let Ok(mut hybrid) = std::fs::read(lib.join("kernel32.dll")) else {
            return;
        };
        // a Wine builtin says so in its DOS stub: blank that out (the real redistributable's)
        for mark in [&b"Wine builtin DLL"[..], b"Wine placeholder DLL"] {
            let stub = hybrid.len().min(0x200);
            if let Some(i) = hybrid[..stub].windows(mark.len()).position(|w| w == mark) {
                hybrid[i..i + mark.len()].fill(b' ');
            }
        }
        let c = std::env::temp_dir().join(format!("vmm-vcx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&c);
        let s32 = c.join("windows/system32");
        std::fs::create_dir_all(&s32).unwrap();
        let cache = c.join("ProgramData/Package Cache/{id}");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("VC_redist.x64.exe"), b"MZ").unwrap();
        let d = dependency("vcredist-x64").unwrap();
        std::fs::write(s32.join("vcruntime140.dll"), &hybrid).unwrap();
        std::fs::write(s32.join("msvcp140.dll"), &hybrid).unwrap();
        std::fs::write(
            s32.join("vcruntime140_1.dll"),
            pe(IMAGE_FILE_MACHINE_AMD64, b""),
        )
        .unwrap();
        assert!(is_arm64x_file(&s32.join("msvcp140.dll")));
        assert_eq!(d.dlls_missing(&c), Vec::<serde_json::Value>::new());
        assert!(d.installed_at(&c).is_some());
        // plain ARM64 (no CHPE metadata): what VCREDIST_ON_ARM64_DLLS expects since main's
        // fa321300 (the x64 bundle lays down the ARM64 runtime), so it counts as installed; an
        // x86-64 msvcp140 in system32 is not the ARM64 runtime and counts as missing
        std::fs::write(s32.join("msvcp140.dll"), pe(IMAGE_FILE_MACHINE_ARM64, b"")).unwrap();
        assert!(!is_arm64x_file(&s32.join("msvcp140.dll")));
        assert_eq!(d.dlls_missing(&c), Vec::<serde_json::Value>::new());
        std::fs::write(s32.join("msvcp140.dll"), pe(IMAGE_FILE_MACHINE_AMD64, b"")).unwrap();
        assert_eq!(d.dlls_missing(&c).len(), 1);
        // a link is never followed
        std::fs::remove_file(s32.join("msvcp140.dll")).unwrap();
        std::fs::write(c.join("real.dll"), &hybrid).unwrap();
        std::os::unix::fs::symlink(c.join("real.dll"), s32.join("msvcp140.dll")).unwrap();
        assert_eq!(d.dlls_missing(&c).len(), 1);
        let _ = std::fs::remove_dir_all(&c);
    }

    #[test]
    fn vcredist_counts_only_real_dlls_of_its_machine() {
        let c = std::env::temp_dir().join(format!("vmm-vcdll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&c);
        let s32 = c.join("windows/system32");
        let w64 = c.join("windows/syswow64");
        std::fs::create_dir_all(&s32).unwrap();
        std::fs::create_dir_all(&w64).unwrap();
        let cache = c.join("ProgramData/Package Cache/{id}");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("VC_redist.x64.exe"), b"MZ").unwrap();
        let d = dependency("vcredist-x64").unwrap();
        // Wine's placeholders only: the bundle cached itself, the DLLs did not land
        for f in ["vcruntime140.dll", "msvcp140.dll", "vcruntime140_1.dll"] {
            std::fs::write(
                s32.join(f),
                pe(IMAGE_FILE_MACHINE_AMD64, b"Wine placeholder DLL"),
            )
            .unwrap();
        }
        assert_eq!(d.dlls_missing(&c).len(), 3);
        assert!(d.installed_at(&c).is_none());
        for f in ["vcruntime140.dll", "msvcp140.dll", "vcruntime140_1.dll"] {
            std::fs::write(
                s32.join(f),
                pe(IMAGE_FILE_MACHINE_AMD64, b"Wine builtin DLL"),
            )
            .unwrap();
        }
        assert_eq!(d.dlls_missing(&c).len(), 3);
        assert!(d.installed_at(&c).is_none());
        // Microsoft's, as an ARM64 Windows gets them: ARM64X vcruntime140/msvcp140 (ARM64
        // header), ARM64EC vcruntime140_1 (x64 header); one for the wrong machine first
        let real = |m| pe(m, b"This program cannot be run in DOS mode");
        std::fs::write(s32.join("vcruntime140.dll"), real(IMAGE_FILE_MACHINE_ARM64)).unwrap();
        std::fs::write(
            s32.join("vcruntime140_1.dll"),
            real(IMAGE_FILE_MACHINE_AMD64),
        )
        .unwrap();
        std::fs::write(s32.join("msvcp140.dll"), real(IMAGE_FILE_MACHINE_AMD64)).unwrap();
        let m = d.dlls_missing(&c);
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0]["found"], "machine 0x8664");
        std::fs::write(s32.join("msvcp140.dll"), real(IMAGE_FILE_MACHINE_ARM64)).unwrap();
        assert!(d.installed_at(&c).is_some());
        // the arm64 bundle lays down the same runtime
        let da = dependency("vcredist-arm64").unwrap();
        std::fs::write(cache.join("VC_redist.arm64.exe"), b"MZ").unwrap();
        assert!(da.dlls_missing(&c).is_empty());
        assert!(da.installed_at(&c).is_some());
        // x86 looks in syswow64 for i386 images
        let d86 = dependency("vcredist-x86").unwrap();
        assert_eq!(d86.dlls_missing(&c).len(), 2);
        // a link is never followed
        std::os::unix::fs::symlink(s32.join("msvcp140.dll"), w64.join("msvcp140.dll")).unwrap();
        assert!(pe_machine(&w64.join("msvcp140.dll")).is_none());
        let _ = std::fs::remove_dir_all(&c);
    }

    #[test]
    fn the_webview2_dependency_is_pinned_pending_and_well_formed() {
        let d = dependency("webview2").unwrap();
        // TOFU: Microsoft publishes no hash, so it is approved manually, not by VMMate.
        assert_eq!(d.pin.status, PinStatus::Pending);
        Fetcher::check_pin(&d.pin).unwrap();
        let f = Fetcher::new(PathBuf::from("/nonexistent"));
        f.check_url(d.pin.url).unwrap();
        assert!(
            d.pin
                .url
                .starts_with("https://msedge.sf.dl.delivery.mp.microsoft.com/")
        );
        assert_eq!(d.args, ["/silent", "/install"]);
        assert!(d.installed.contains(&"*"));
        // Installer pins and dependency pins are separate catalogues.
        assert!(known("webview2").is_none());
        assert!(dependency("sample-settings").is_none());
        assert_eq!(
            dependency_ids(),
            [
                "webview2",
                "vcredist-x64",
                "vcredist-x86",
                "vcredist-arm64",
                "directx-jun2010",
                "directx-jun2010-x64",
            ]
        );
    }

    /// A dependency whose publisher now serves different bytes is refused before anything
    /// is staged or run, exactly like an app installer.
    #[test]
    fn a_dependency_with_a_new_hash_is_refused() {
        let (root, mut pin) = fixture("depmismatch", &content());
        pin.sha256 = leak("1".repeat(64));
        let d = Dependency {
            pin,
            args: &["/silent", "/install"],
            timeout_ms: 1000,
            installed: &["x"],
            dlls: &[],
            steps: &[],
            member: None,
            extra: false,
            requires: None,
            on_path: None,
            low_image: false,
            licence: None,
        };
        let e = Fetcher::for_tests(root.join("cache"))
            .fetch(&d.pin)
            .unwrap_err();
        assert_eq!(e.kind(), "hash_mismatch");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn install_proof_matches_one_version_directory_and_never_a_symlink() {
        let root = tmp("proof");
        let c = root.join("drive_c");
        let d = Dependency {
            installed: &["Program Files (x86)", "Vendor", "*", "rt.exe"],
            ..WEBVIEW2
        };
        assert!(d.installed_at(&c).is_none(), "nothing installed");
        let app = c.join("Program Files (x86)").join("Vendor");
        std::fs::create_dir_all(app.join("1.0")).unwrap();
        assert!(
            d.installed_at(&c).is_none(),
            "a version dir without the file"
        );
        std::fs::write(app.join("1.0").join("rt.exe"), b"x").unwrap();
        assert_eq!(d.installed_at(&c).unwrap(), app.join("1.0").join("rt.exe"));
        std::fs::create_dir_all(app.join("2.0")).unwrap();
        std::fs::write(app.join("2.0").join("rt.exe"), b"x").unwrap();
        assert_eq!(
            d.installed_at(&c).unwrap(),
            app.join("2.0").join("rt.exe"),
            "newest first"
        );
        // A directory where the file belongs does not count.
        std::fs::remove_dir_all(app.join("2.0")).unwrap();
        std::fs::create_dir_all(app.join("2.0").join("rt.exe")).unwrap();
        assert_eq!(d.installed_at(&c).unwrap(), app.join("1.0").join("rt.exe"));
        // A symlink planted by the guest (to a file or a directory) is not followed.
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("rt.exe"), b"x").unwrap();
        std::fs::remove_dir_all(&app).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::os::unix::fs::symlink(&outside, app.join("3.0")).unwrap();
        assert!(d.installed_at(&c).is_none(), "symlinked version dir");
        std::fs::create_dir_all(app.join("1.0")).unwrap();
        std::os::unix::fs::symlink(outside.join("rt.exe"), app.join("1.0").join("rt.exe")).unwrap();
        assert!(d.installed_at(&c).is_none(), "symlinked file");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// runtimes-auto: with VMMATE_RUNTIMES_EXTRA off, only the default catalogue (incl. DirectX)
    /// is offered; XNA, OpenAL and PhysX stay behind the switch.
    #[test]
    fn extra_runtimes_off_leave_the_catalogue_as_it_was() {
        assert_eq!(
            dependency_ids_in(false),
            [
                "webview2",
                "vcredist-x64",
                "vcredist-x86",
                "vcredist-arm64",
                "directx-jun2010",
                "directx-jun2010-x64",
            ]
        );
        for id in ["directx-jun2010", "directx-jun2010-x64"] {
            assert_eq!(dependency_in(id, false).unwrap().pin.id, id);
            assert_eq!(dependency_in(id, true).unwrap().pin.id, id);
        }
        for id in [
            "xna40",
            "openal",
            "physx-legacy",
            "openal-x64",
            "physx-legacy-x64",
        ] {
            assert!(dependency_in(id, false).is_none(), "{id}");
            assert_eq!(dependency_in(id, true).unwrap().pin.id, id);
        }
        assert_eq!(
            dependency_ids_in(true)[4..],
            [
                "directx-jun2010",
                "xna40",
                "openal",
                "physx-legacy",
                "directx-jun2010-x64",
                "openal-x64",
                "physx-legacy-x64"
            ]
        );
        for d in [&WEBVIEW2, &VCREDIST_X64, &VCREDIST_X86, &VCREDIST_ARM64] {
            assert!(!d.extra && d.steps.is_empty() && d.member.is_none());
            let args: Vec<String> = d.args.iter().map(|a| a.to_string()).collect();
            assert_eq!(d.commands(), [("{file}".to_string(), args)]);
            assert_eq!(d.staged_name(), d.pin.file_name);
            // nothing new in what a dependency serializes to
            let v = serde_json::to_value(d).unwrap();
            assert!(
                v.get("steps").is_none() && v.get("member").is_none() && v.get("extra").is_none()
            );
        }
        assert!(dependency_in("dotnet48", true).is_none());
    }

    #[test]
    fn new_runtime_pins_are_vendor_https_approved_and_well_formed() {
        let hex = |s: &str| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let hosts = [
            ("directx-jun2010", "download.microsoft.com"),
            ("xna40", "download.microsoft.com"),
            ("openal", "www.openal.org"),
            ("physx-legacy", "us.download.nvidia.com"),
            ("directx-jun2010-x64", "download.microsoft.com"),
            ("openal-x64", "www.openal.org"),
            ("physx-legacy-x64", "us.download.nvidia.com"),
        ];
        for (id, host) in hosts {
            let d = dependency_in(id, true).unwrap();
            let p = &d.pin;
            let is_directx = id.starts_with("directx-jun2010");
            assert_eq!(d.extra, !is_directx, "{id}");
            // all are approved; non-consent runtimes show a notice
            assert_eq!(p.status, PinStatus::Approved, "{id}");
            let l = d.licence.unwrap_or_else(|| panic!("{id}: no licence"));
            assert!(hex(l.text_sha256) && l.url.starts_with("https://"), "{id}");
            if is_directx {
                assert_eq!(d.notice(), None, "{id}");
            } else {
                assert_eq!(
                    d.notice().unwrap(),
                    format!("VMMate installed {} ({} license)", l.runtime, l.holder)
                );
            }
            assert!(p.url.starts_with(&format!("https://{host}/")), "{id}");
            assert!(p.url.ends_with(p.file_name), "{id}");
            Fetcher::check_pin(p).unwrap();
            Fetcher::new(PathBuf::from("/x")).check_url(p.url).unwrap();
            assert!(p.size.is_some_and(|s| s > 0 && s <= p.max_bytes), "{id}");
            assert!(!d.installed.is_empty() && d.timeout_ms >= 300_000, "{id}");
            if let Some((dir, file, _)) = d.dlls.first() {
                assert_eq!(d.installed.join("/"), format!("{dir}/{file}"), "{id}");
            }
            for (dir, _, m) in d.dlls {
                assert!(
                    [
                        ("windows/syswow64", IMAGE_FILE_MACHINE_I386),
                        ("windows/system32", IMAGE_FILE_MACHINE_AMD64),
                        (PHYSX_COMMON, IMAGE_FILE_MACHINE_I386),
                        (PHYSX_COMMON, IMAGE_FILE_MACHINE_AMD64),
                    ]
                    .contains(&(*dir, *m)),
                    "{id}"
                );
            }
            // an -x64 entry is its runtime's installer with a 64-bit proof added
            if let Some(base) = id.strip_suffix("-x64") {
                let b = dependency_in(base, true).unwrap();
                assert_eq!((p.url, p.sha256), (b.pin.url, b.pin.sha256), "{id}");
                assert_eq!(d.commands(), b.commands(), "{id}");
                assert!(
                    d.dlls.iter().any(|x| x.2 == IMAGE_FILE_MACHINE_AMD64),
                    "{id}"
                );
                assert!(
                    b.dlls.iter().all(|x| x.2 == IMAGE_FILE_MACHINE_I386),
                    "{id}"
                );
                assert_eq!(d.dlls[..b.dlls.len()], *b.dlls, "{id}");
            }
            if let Some(m) = &d.member {
                assert!(
                    hex(m.sha256) && m.name.ends_with(".exe") && m.max_bytes > 0,
                    "{id}"
                );
                assert_eq!(d.staged_name(), m.name);
            }
            // every command passes the step check with a scratch folder
            for (prog, args) in d.commands() {
                substitute(
                    &prog,
                    &args,
                    "C:\\vmmate\\staged\\f",
                    Some("C:\\windows\\temp\\t"),
                )
                .unwrap();
            }
        }
        assert_eq!(
            DIRECTX_JUN2010.commands(),
            [
                (
                    "{file}".to_string(),
                    vec!["/Q".to_string(), "/T:{dir}".to_string()]
                ),
                (
                    "{dir}\\DXSETUP.exe".to_string(),
                    vec!["/silent".to_string()]
                ),
            ]
        );
        assert_eq!(XNA40.commands()[0].0, "msiexec");
        assert_eq!(
            PHYSX_LEGACY.commands()[0].1,
            ["/i", "{file}", "/qn", "/norestart"]
        );
        assert_eq!(
            OPENAL.commands(),
            [("{file}".to_string(), vec!["/s".to_string()])]
        );
        assert_eq!(OPENAL.staged_name(), "oalinst.exe");
    }

    #[test]
    fn runtime_for_dll_learns_the_new_families_only_when_on() {
        let fam = [
            ("d3dx9_24.dll", "directx-jun2010"),
            ("D3DX9_43", "directx-jun2010"),
            ("d3dx10_43.dll", "directx-jun2010"),
            ("d3dx11_42.dll", "directx-jun2010"),
            ("xinput1_1.dll", "directx-jun2010"),
            ("xinput1_2.dll", "directx-jun2010"),
            ("xinput1_3.dll", "directx-jun2010"),
            ("xaudio2_7.dll", "directx-jun2010"),
            ("x3daudio1_7.dll", "directx-jun2010"),
            ("xactengine3_7.dll", "directx-jun2010"),
            ("d3dcompiler_43.dll", "directx-jun2010"),
            ("d3dcompiler_33.dll", "directx-jun2010"),
            ("OpenAL32.dll", "openal"),
            ("PhysXLoader.dll", "physx-legacy"),
        ];
        for (dll, id) in fam {
            assert_eq!(runtime_for_dll_in(dll, "i386", true), Some(id), "{dll}");
            // x86-64 programs get the entry whose proof holds the 64-bit DLLs too
            let x64 = format!("{id}-x64");
            assert_eq!(
                runtime_for_dll_in(dll, "x86_64", true),
                Some(x64.as_str()),
                "{dll}"
            );
            if id == "directx-jun2010" {
                assert_eq!(runtime_for_dll_in(dll, "i386", false), Some(id), "{dll}");
                assert_eq!(
                    runtime_for_dll_in(dll, "x86_64", false),
                    Some(x64.as_str()),
                    "{dll}"
                );
            } else {
                for m in ["i386", "x86_64"] {
                    assert_eq!(runtime_for_dll_in(dll, m, false), None, "{dll} {m}");
                }
            }
            assert_eq!(runtime_for_dll_in(dll, "arm64", true), None, "{dll}");
        }
        // XNA is routed by installer intel's need (4.0 vs 3.1), never by an assembly name
        for dll in [
            "Microsoft.Xna.Framework.dll",
            "Microsoft.Xna.Framework.Game.dll",
        ] {
            assert_eq!(runtime_for_dll_in(dll, "i386", true), None, "{dll}");
        }
        // A3's exclusions and Windows' own DLLs stay out
        for dll in [
            "d3dcompiler_46.dll",
            "d3dcompiler_47.dll",
            "d3dcsx_44.dll",
            "xinput1_4.dll",
            "xaudio2_9.dll",
            "d3d9.dll",
            "msvcr71.dll",
        ] {
            assert_eq!(runtime_for_dll_in(dll, "i386", true), None, "{dll}");
        }
        // VC++ unchanged either way
        for extra in [false, true] {
            assert_eq!(
                runtime_for_dll_in("vcruntime140.dll", "x86_64", extra),
                Some("vcredist-x64")
            );
            assert_eq!(
                runtime_for_dll_in("msvcp140_1", "i386", extra),
                Some("vcredist-x86")
            );
            assert_eq!(
                runtime_for_dll_in("concrt140", "arm64", extra),
                Some("vcredist-arm64")
            );
        }
        // DirectX is installable by default so runtime_unavailable no longer names it; XNA stays.
        assert_eq!(runtime_unavailable("d3dx9_43.dll"), None);
        assert_eq!(
            runtime_unavailable("Microsoft.Xna.Framework.dll"),
            Some("xna40")
        );
    }

    #[test]
    fn needs_route_to_dependencies() {
        use NeedRoute::*;
        for extra in [false, true] {
            for id in [
                "vcredist-x64",
                "vcredist-x86",
                "vcredist-arm64",
                "directx-jun2010",
                "openal",
                "physx-legacy",
            ] {
                assert_eq!(route_need(id, extra), ImportCheck(id), "{id}");
            }
            for id in ["dotnetfx", "dotnet-desktop-runtime"] {
                assert_eq!(
                    route_need(id, extra),
                    Unavailable(DOTNET_ROUTE.into()),
                    "{id}"
                );
            }
            for id in [
                "dotnet-runtime",
                "xna31",
                "vcredist2010-x86",
                "vc-debug-runtime",
                "vcredist",
                "webview2",
            ] {
                assert!(matches!(route_need(id, extra), Unavailable(_)), "{id}");
            }
        }
        assert_eq!(route_need("xna40", true), Install("xna40"));
        assert!(
            matches!(route_need("xna40", false), Unavailable(w) if w.contains("VMMATE_RUNTIMES_EXTRA"))
        );
    }

    #[test]
    fn install_steps_are_checked_before_they_run() {
        let f = "C:\\vmmate\\staged\\a b.exe";
        let d = Some("C:\\windows\\temp\\t");
        let s = |p: &str, a: &[&str], dir: Option<&str>| {
            substitute(
                p,
                &a.iter().map(|x| x.to_string()).collect::<Vec<_>>(),
                f,
                dir,
            )
        };
        assert_eq!(
            s("{file}", &["/S"], None).unwrap(),
            (f.to_string(), vec!["/S".to_string()])
        );
        assert_eq!(
            s("msiexec", &["/i", "{file}", "/qn"], None).unwrap().1,
            ["/i", f, "/qn"]
        );
        assert_eq!(
            s("{file}", &["/Q", "/T:{dir}"], d).unwrap().1,
            ["/Q", "/T:C:\\windows\\temp\\t"]
        );
        assert_eq!(
            s("{dir}\\DXSETUP.exe", &["/silent"], d).unwrap().0,
            "C:\\windows\\temp\\t\\DXSETUP.exe"
        );
        assert_eq!(
            s("msiexec", &["/i", "{dir}\\sub\\vc_red.msi", "/qn"], d)
                .unwrap()
                .1[1],
            "C:\\windows\\temp\\t\\sub\\vc_red.msi"
        );
        for (p, a) in [
            ("cmd.exe", &["/c", "x"][..]),
            ("C:\\x.exe", &[][..]),
            ("{dir}\\..\\x.exe", &[][..]),
            ("{dir}\\a\\\\b.exe", &[][..]),
            ("{dir}\\.\\b.exe", &[][..]),
            ("{dir}\\x.bat", &[][..]),
            ("{dir}\\a b.exe", &[][..]),
            ("{dir}\\c:x.exe", &[][..]),
            ("{dir}\\a/b.exe", &[][..]),
            ("{file}", &["{dir}\\..\\x"][..]),
            ("{file}", &["{dir}x"][..]),
            ("{file}", &["{dir}\\a {dir}"][..]),
            ("{file}", &["{env}"][..]),
            ("{file}", &["a\nb"][..]),
            ("msiexec", &["/i", "{dir}\\%TEMP%.msi"][..]),
        ] {
            let e = s(p, a, d).unwrap_err();
            assert_eq!(e.kind(), "policy_violation", "{p} {a:?}");
        }
        // An installer whose path holds the text "{dir}" is put in as it is
        let odd = "C:\\vmmate\\install\\a{dir}b.exe";
        let raw = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            substitute("msiexec", &raw(&["/i", "{file}", "/qn"]), odd, None)
                .unwrap()
                .1[1],
            odd
        );
        assert_eq!(
            substitute("{file}", &raw(&["/Q", "/T:{dir}"]), odd, d).unwrap(),
            (
                odd.to_string(),
                vec!["/Q".to_string(), "/T:C:\\windows\\temp\\t".to_string()]
            )
        );
        // {dir} named with no scratch folder
        assert!(s("{dir}\\DXSETUP.exe", &[], None).is_err());
        assert!(s("{file}", &["/T:{dir}"], None).is_err());
    }

    /// The installer inside a pinned zip (OpenAL): taken out with macOS's unzip, checked against its
    /// own hash, reused once there, and never kept when it does not match.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test makes its zip with macOS's zip"
    )]
    fn a_zip_member_is_extracted_and_checked() {
        let root = tmp("member");
        let cache = root.join("cache").join("x");
        std::fs::create_dir_all(&cache).unwrap();
        let inner = root.join("oalinst.exe");
        std::fs::write(&inner, b"MZ the installer").unwrap();
        let zip = cache.join("oalinst.zip");
        let ok = std::process::Command::new("/usr/bin/zip")
            .arg("-j")
            .arg("-q")
            .arg(&zip)
            .arg(&inner)
            .status()
            .unwrap();
        assert!(ok.success());
        let fetched = Fetched {
            path: zip.clone(),
            sha256: String::new(),
            bytes: 0,
            cached: true,
            resumed_from: 0,
            download_ms: 0,
            signature: None,
        };
        let good = Member {
            name: "oalinst.exe",
            sha256: leak(sha256_file(&inner).unwrap()),
            max_bytes: 1 << 20,
        };
        let out = extract_member(&fetched, &good).unwrap();
        assert_eq!(out, cache.join("oalinst.exe"));
        assert_eq!(std::fs::read(&out).unwrap(), b"MZ the installer");
        // cached: reused as long as it matches
        assert_eq!(extract_member(&fetched, &good).unwrap(), out);
        std::fs::remove_file(&out).unwrap();
        let wrong = Member {
            sha256: leak("1".repeat(64)),
            ..good
        };
        assert_eq!(
            extract_member(&fetched, &wrong).unwrap_err().kind(),
            "hash_mismatch"
        );
        let small = Member {
            max_bytes: 4,
            ..good
        };
        assert_eq!(
            extract_member(&fetched, &small).unwrap_err().kind(),
            "hash_mismatch"
        );
        let missing = Member {
            name: "nothere.exe",
            ..good
        };
        assert!(extract_member(&fetched, &missing).is_err());
        for bad in ["", "-x.exe", ".x", "a/b.exe", "a*.exe"] {
            let m = Member {
                name: leak(bad.to_string()),
                ..good
            };
            assert_eq!(
                extract_member(&fetched, &m).unwrap_err().kind(),
                "invalid_argument",
                "{bad}"
            );
        }
        assert!(!cache.join("oalinst.exe").exists() && !cache.join("oalinst.exe.part").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Validator and runner together: every program a step can become
    /// passes the runner's own path check.
    #[test]
    fn every_substituted_program_is_a_path_the_runner_takes() {
        let env = Path::new("/env");
        let file = "C:\\vmmate\\staged\\setup.exe";
        let dir = Some("C:\\windows\\temp\\vmmate-install-1-2-3");
        let mut cmds: Vec<(String, Vec<String>)> = dependency_ids_in(true)
            .into_iter()
            .flat_map(|id| dependency_in(id, true).unwrap().commands())
            .collect();
        // the shapes installer intel produces (intel.rs: {file}, msiexec, {dir}\\member)
        cmds.push((
            "msiexec".into(),
            vec!["/i".into(), "{file}".into(), "/qn".into()],
        ));
        cmds.push(("{dir}\\vc_red.msi".into(), vec![]));
        cmds.push(("{dir}\\sub\\setup.exe".into(), vec!["/q".into()]));
        for (p, a) in cmds {
            let (prog, _) = substitute(&p, &a, file, dir).unwrap();
            crate::engine::dos_to_host(env, &prog).unwrap_or_else(|e| panic!("{p}: {e}"));
        }
        assert_eq!(substitute("msiexec", &[], file, None).unwrap().0, MSIEXEC);
    }

    #[test]
    fn xna_needs_dotnet4_in_the_environment() {
        let root = tmp("requires");
        let c = root.join("drive_c");
        std::fs::create_dir_all(&c).unwrap();
        assert!(XNA40.refused_in(&c).unwrap().contains(".NET Framework 4"));
        for d in [
            &DIRECTX_JUN2010,
            &OPENAL,
            &PHYSX_LEGACY,
            &VCREDIST_X86,
            &WEBVIEW2,
        ] {
            assert_eq!(d.refused_in(&c), None, "{}", d.pin.id);
        }
        let mono = c.join("windows/mono/mono-2.0/lib/mono/4.5");
        std::fs::create_dir_all(&mono).unwrap();
        std::fs::write(mono.join("mscorlib.dll"), b"MZ").unwrap();
        assert_eq!(XNA40.refused_in(&c), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
    /// The PhysX MSI's proof: both loaders in its Common folder and that folder on the system PATH
    /// (the MSI removes the system-folder copies).
    #[test]
    fn physx_proof_is_its_common_folder_and_the_system_path() {
        let root = tmp("physx");
        let c = root.join("drive_c");
        let common = c.join(PHYSX_COMMON);
        std::fs::create_dir_all(&common).unwrap();
        std::fs::write(
            common.join("PhysXLoader.dll"),
            pe(IMAGE_FILE_MACHINE_I386, b""),
        )
        .unwrap();
        let hive = |path: &str| {
            let text = format!(
                r#"WINE REGISTRY Version 2

[System\\CurrentControlSet\\Control\\Session Manager] 1730000000
"PATH"="C:\\elsewhere"

[System\\ControlSet001\\Control\\Session Manager\\Environment] 1730000000
#time=1db0000000000000
"ComSpec"="C:\\windows\\system32\\cmd.exe"
{path}
"#
            );
            std::fs::write(root.join("system.reg"), text).unwrap();
        };
        let want = r"C:\Program Files (x86)\NVIDIA Corporation\PhysX\Common";
        hive(r#""PATH"=str(2):"C:\\windows\\system32;C:\\windows""#);
        assert_eq!(PHYSX_LEGACY.path_missing(&c).as_deref(), Some(want));
        assert_eq!(PHYSX_LEGACY.installed_at(&c), None);
        hive(
            r#""Path"=str(2):"C:\\windows\\system32;%ProgramFiles(x86)%\\NVIDIA Corporation\\PhysX\\COMMON\\""#,
        );
        assert_eq!(PHYSX_LEGACY.path_missing(&c), None);
        assert_eq!(
            PHYSX_LEGACY.installed_at(&c),
            Some(common.join("PhysXLoader.dll"))
        );
        // the 64-bit entry also needs PhysXLoader64
        assert_eq!(PHYSX_LEGACY_X64.installed_at(&c), None);
        std::fs::write(
            common.join("PhysXLoader64.dll"),
            pe(IMAGE_FILE_MACHINE_AMD64, b""),
        )
        .unwrap();
        assert!(PHYSX_LEGACY_X64.installed_at(&c).is_some());
        // no hive, or the entry only in another key: not on PATH
        std::fs::remove_file(root.join("system.reg")).unwrap();
        assert_eq!(PHYSX_LEGACY.installed_at(&c), None);
        // no other runtime checks the PATH
        assert!(
            DEPENDENCIES
                .iter()
                .all(|d| d.on_path.is_none() || d.pin.id.starts_with("physx-legacy"))
        );
        assert_eq!(DIRECTX_JUN2010.path_missing(&c), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Wine keeps the value under ControlSet001 (CurrentControlSet is a link to it); a hive that
    /// stores CurrentControlSet itself is read too, ControlSet001 first.
    #[test]
    fn system_path_reads_controlset001_then_currentcontrolset() {
        let set001 = r#"[System\\ControlSet001\\Control\\Session Manager\\Environment] 1
"PATH"=str(2):"C:\\a""#;
        let current = r#"[System\\CurrentControlSet\\Control\\Session Manager\\Environment] 1
"Path"="C:\\b""#;
        let other = r#"[System\\ControlSet002\\Control\\Session Manager\\Environment] 1
"PATH"="C:\\c""#;
        assert_eq!(system_path(set001).as_deref(), Some(r"C:\a"));
        assert_eq!(system_path(current).as_deref(), Some(r"C:\b"));
        assert_eq!(system_path(other), None);
        for h in [
            format!("{current}\n\n{set001}\n"),
            format!("{set001}\n\n{current}\n"),
        ] {
            assert_eq!(system_path(&h).as_deref(), Some(r"C:\a"), "{h}");
        }
        assert_eq!(
            system_path(
                r#"[System\\ControlSet001\\Control] 1
"PATH"="C:\\d""#
            ),
            None
        );
    }

    #[test]
    fn path_entries_match_in_any_case_with_or_without_a_trailing_backslash() {
        let d = r"C:\Program Files (x86)\NVIDIA Corporation\PhysX\Common";
        assert!(path_holds(
            r"c:\program files (x86)\nvidia corporation\physx\common\;C:\x",
            d
        ));
        assert!(path_holds(
            r"C:\x; %PROGRAMFILES(X86)%\NVIDIA Corporation\PhysX\Common",
            d
        ));
        assert!(!path_holds(
            r"C:\Program Files (x86)\NVIDIA Corporation\PhysX",
            d
        ));
        assert!(!path_holds(
            r"C:\Program Files (x86)\NVIDIA Corporation\PhysX\Common\x",
            d
        ));
        assert!(!path_holds("", d));
    }

    #[test]
    fn only_directx_runs_on_the_low_image_loader() {
        for d in DEPENDENCIES {
            assert_eq!(
                d.low_image,
                d.pin.id.starts_with("directx-jun2010"),
                "{}",
                d.pin.id
            );
        }
    }

    #[test]
    fn component_offered_matches_approved_pins() {
        use vmmate_store::consent::{Component, of_dependency};
        for c in Component::ALL {
            let deps: Vec<&Dependency> = DEPENDENCIES
                .into_iter()
                .filter(|d| of_dependency(d.pin.id) == Some(c))
                .collect();
            assert!(!deps.is_empty(), "{c:?} has no dependency pins");
            let all_approved = deps.iter().all(|d| d.pin.status == PinStatus::Approved);
            assert_eq!(
                c.offered(),
                all_approved,
                "{c:?}: offered() must match whether every pin of the component is Approved"
            );
        }
    }

    #[test]
    fn directx_consent_terms_url_matches_licence_url() {
        use vmmate_store::consent::Component;
        for d in [&DIRECTX_JUN2010, &DIRECTX_JUN2010_X64] {
            let url = d.licence.expect("DirectX has a licence").url;
            assert_eq!(Component::DirectX.terms_url(), url, "{}", d.pin.id);
        }
    }

    #[test]
    fn substitute_accepts_mono_fakes_installer_and_refuses_other_absolute_paths() {
        let f =
            "C:\\vmmate\\staged\\run-0123456789abcdef0123456789abcdef\\wine-mono-10.4.1-x86.msi";
        let args = vec![crate::monort::FAKES_INF.to_string()];
        let (prog, out) = substitute(crate::monort::FAKES_INSTALLER, &args, f, None).unwrap();
        assert_eq!(prog, crate::monort::FAKES_INSTALLER);
        assert_eq!(out, args);

        let prefix_ext = format!("{}x", crate::monort::FAKES_INSTALLER);
        let prefix_sub = format!("{}\\extra.exe", crate::monort::FAKES_INSTALLER);
        for bad in [
            "C:\\windows\\system32\\cmd.exe",
            prefix_ext.as_str(),
            prefix_sub.as_str(),
        ] {
            let e = substitute(bad, &[], f, None).unwrap_err();
            assert_eq!(e.kind(), "policy_violation", "{bad}");
        }

        Fetcher::check_pin(&WINE_MONO.pin).unwrap();
        for (p, a) in WINE_MONO.commands() {
            let (prog, _) = substitute(&p, &a, f, None).unwrap();
            crate::engine::dos_to_host(Path::new("/env"), &prog).unwrap();
        }
    }

    #[test]
    fn route_need_uses_wine_mono_for_dotnetfx_only_when_packed() {
        use NeedRoute::*;
        for extra in [false, true] {
            assert_eq!(
                route_need_in("dotnetfx", extra, true),
                Install(WINE_MONO.pin.id)
            );
            assert_eq!(
                route_need_in("dotnetfx", extra, false),
                Unavailable(DOTNET_ROUTE.into())
            );
            assert_eq!(
                route_need_in("dotnet-desktop-runtime", extra, true),
                Unavailable(DOTNET_ROUTE.into())
            );
            assert_eq!(
                route_need_in("dotnet-desktop-runtime", extra, false),
                Unavailable(DOTNET_ROUTE.into())
            );
        }
    }

    #[test]
    fn wine_mono_installed_at_requires_both_dlls_and_the_last_file() {
        let root = tmp("mono-proof");
        let c = root.join("drive_c");
        let bin = c.join("windows/mono/mono-2.0/bin");
        std::fs::create_dir_all(&bin).unwrap();
        assert!(WINE_MONO.installed_at(&c).is_none());
        assert_eq!(WINE_MONO.dlls_missing(&c).len(), 2);

        // Only 64-bit DLL: still missing the 32-bit one.
        let dll64 = bin.join("libmono-2.0-x86_64.dll");
        let dll32 = bin.join("libmono-2.0-x86.dll");
        std::fs::write(&dll64, pe(IMAGE_FILE_MACHINE_AMD64, b"Wine builtin DLL")).unwrap();
        assert!(WINE_MONO.installed_at(&c).is_none());
        assert_eq!(WINE_MONO.dlls_missing(&c).len(), 1);

        // Both DLLs present with matching machines, the last step not done: stopped halfway.
        std::fs::write(&dll32, pe(IMAGE_FILE_MACHINE_I386, b"Wine builtin DLL")).unwrap();
        assert!(WINE_MONO.dlls_missing(&c).is_empty());
        assert!(WINE_MONO.installed_at(&c).is_none());
        let last = c.join("windows/Microsoft.NET/Framework64/v4.0.30319/diasymreader.dll");
        std::fs::create_dir_all(last.parent().unwrap()).unwrap();
        std::fs::write(&last, b"MZ").unwrap();
        assert_eq!(WINE_MONO.installed_at(&c), Some(last));

        // Only the 32-bit DLL: the 64-bit one is missing.
        std::fs::remove_file(&dll64).unwrap();
        assert!(WINE_MONO.installed_at(&c).is_none());
        assert_eq!(WINE_MONO.dlls_missing(&c).len(), 1);

        std::fs::write(&dll64, pe(IMAGE_FILE_MACHINE_AMD64, b"Wine builtin DLL")).unwrap();
        assert!(WINE_MONO.installed_at(&c).is_some());

        std::fs::write(
            &dll64,
            pe(IMAGE_FILE_MACHINE_AMD64, b"Wine placeholder DLL"),
        )
        .unwrap();
        assert!(WINE_MONO.installed_at(&c).is_none());
        assert_eq!(WINE_MONO.dlls_missing(&c).len(), 1);

        std::fs::write(&dll64, pe(IMAGE_FILE_MACHINE_I386, b"Wine builtin DLL")).unwrap();
        assert!(WINE_MONO.installed_at(&c).is_none());
        assert_eq!(WINE_MONO.dlls_missing(&c).len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}
