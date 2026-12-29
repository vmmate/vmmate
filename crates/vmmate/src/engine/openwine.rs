//! Open-Wine adapter: VMMate's engine. Uses an LGPL Wine
//! build (Gcenx 11.18 today, our patched builds from slice 2a). Base prefixes are made
//! by VMMate itself (`base_create`, wineboot inside the sandbox) and live under
//! `<home>/bases`; environments are clones under `<home>/prefixes`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{Engine, EngineCmd};
use crate::error::{Error, Result};

pub struct OpenWine {
    app: PathBuf,
    bases: PathBuf,
    prefixes: PathBuf,
    /// Engine-declared environment (from `Contents/Resources/vmmate-engine.json`),
    /// e.g. WINEMSYNC=1 for builds with msync. Allowlisted keys only.
    engine_env: Vec<(String, String)>,
    /// The engine's native architecture (manifest `"arch"`): Rosetta x86_64 engines, or
    /// the native arm64 engine (docs/designs/arm64-wine.md), whose PE modules are
    /// `aarch64-windows` and which has no 32-bit side yet.
    arch: EngineArch,
    /// Per-base data roots (VMMATE_DATA_ROOTS); None: every base and prefix in the home.
    data_roots: Option<crate::dataroots::DataRoots>,
}

/// Which Wine build an engine is (manifest `"arch"`, default `x86_64`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineArch {
    /// x86_64 unix side under Rosetta, x86_64-windows + i386-windows PE modules.
    X86_64,
    /// Native aarch64-apple-darwin unix side, aarch64-windows PE modules.
    Arm64,
}

impl EngineArch {
    /// The engine's 64-bit PE module directory under `lib/wine`.
    pub fn pe64_dir(self) -> &'static str {
        match self {
            EngineArch::X86_64 => "x86_64-windows",
            EngineArch::Arm64 => "aarch64-windows",
        }
    }

    /// The engine's unix module directory under `lib/wine`.
    pub fn unix_dir(self) -> &'static str {
        match self {
            EngineArch::X86_64 => "x86_64-unix",
            EngineArch::Arm64 => "aarch64-unix",
        }
    }
}

/// `{"arch": "arm64"}` -> Arm64; anything else (or no manifest) is the x86_64 engine.
pub fn parse_engine_arch(text: &str) -> EngineArch {
    match serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .as_ref()
        .and_then(|v| v["arch"].as_str())
    {
        Some("arm64") => EngineArch::Arm64,
        _ => EngineArch::X86_64,
    }
}

/// Variables an engine manifest may set. Anything else is ignored: a manifest must not
/// be able to change the prefix, loader paths or debug channels.
/// `VMMATE_GL_LEGACY=apple`: legacy GL contexts on Apple's 2.1 instead of winemagic's
/// compatibility layer (docs/designs/gl-compat.md). `VMMATE_REGMIRROR=0` / `VMMATE_REGFAST=0`:
/// no registry mirror / no reads from it (patch 0040, docs/designs/vmmate-server.md; A/B
/// engines and a kill switch). `VMMATE_USERMIRROR=0` / `VMMATE_USERFAST=0`: the same for the
/// user mirror (window properties, atoms, hook chains, window records; patch 0049).
/// `VMMATE_REGSERVER=0`: the registry stays in Wine's wineserver
/// instead of the native vmmate-server (patch 0046; A/B engines and a kill switch).
/// `VMMATE_TIMER_COALESCE=0`: AFD poll timeouts end exactly, not
/// on the process's timer tick (patch 0047; A/B engines and a kill switch).
/// `VMMATE_BATCH=0`: each window request goes to the wineserver on its own, none kept for the
/// thread's next request (patch 0050; A/B engines and a kill switch).
/// `VMMATE_EVENT_RECYCLE=0`: closed unnamed events are closed, not kept for the next
/// NtCreateEvent (patch 0051; A/B engines and a kill switch).
/// `VMMATE_POPUP_SURFACES=shared`: owned popups draw into their frame file like top-level
/// windows instead of private memory (winemagic; A/B engines and a kill switch).
/// `VMMATE_PAGE_4K=1`: 4 KiB-page processes on entitled native arm64 engines
/// (patches-arm64/0012, arm64-wine.md section 12).
/// `VMMATE_NT*`: vmmate-nt's routing switches (patch 0059, docs/designs/vmmate-nt.md): `=0` for
/// everything or one family, and the lists of single system calls (longer values allowed,
/// [`ENGINE_ENV_LIST_MAX`]). Its counters and tracer are switched on per environment by
/// directories in the prefix, never from a manifest.
const ENGINE_ENV_ALLOWED: &[&str] = &[
    "WINEMSYNC",
    "WINEESYNC",
    "WINE_LARGE_ADDRESS_AWARE",
    // `1`: VirtualProtect reports a written write-copy image page as PAGE_READWRITE, as Windows
    // does (CodeWeavers' LGPL change, hack 22996, in the engine's ntdll; Chromium/CEF renderers
    // CHECK it, such as Battle.net's renderer). Test engines only for now.
    "WINE_SIMULATE_WRITECOPY",
    "VMMATE_GL_LEGACY",
    // `winemac`: display "desktop" keeps winemac's own CGL driver instead of winemagic's GL
    // (lane engine patch, docs/designs/gl-compat.md; A/B engines and a kill switch)
    "VMMATE_GL_DESKTOP",
    // `0`: Vulkan on display "desktop" keeps the driver's CAMetalLayer surfaces instead of the
    // headless swapchain + layer feed (lane engine patch, docs/designs/present-desktop.md)
    "VMMATE_VK_FEED",
    "VMMATE_REGMIRROR",
    "VMMATE_REGFAST",
    "VMMATE_USERMIRROR",
    "VMMATE_USERFAST",
    "VMMATE_REGSERVER",
    // `0`: no local registry opens, per process / per server (docs/designs/registry.md; A/B
    // engines and a kill switch)
    "VMMATE_REGLOCAL",
    "VMMATE_REG_LOCAL",
    "VMMATE_TIMER_COALESCE",
    "VMMATE_BATCH",
    "VMMATE_EVENT_RECYCLE",
    "VMMATE_POPUP_SURFACES",
    "VMMATE_PAGE_4K",
    // `0`: a 4 KiB-page process starts its children at 16 KiB, which then re-exec themselves at 4 KiB
    // (K5.7 A/B switch, crates/vmmate-ntmem spawn.rs start_4k)
    "VMMATE_SPAWN_4K",
    // `0`: native code sections are copied (patches-arm64 0011) instead of mapped from the engine's
    // signed carriers (crates/vmmate-ntmem carrier.rs; kill switch for engine copies)
    "VMMATE_IMG_CARRIER",
    // `1`: vmmate-nt's per-process counters on stderr at exit (diagnostics, A/B copies of an engine)
    "VMMATE_NT_OBJ_STATS",
    "VMMATE_NT",
    "VMMATE_NT_FILE",
    "VMMATE_NT_SECTION",
    "VMMATE_NT_VM",
    "VMMATE_NT_WAIT",
    "VMMATE_NT_SYNC",
    "VMMATE_NT_EXC",
    "VMMATE_NT_PROC",
    "VMMATE_NT_OBJ",
    "VMMATE_NT_TIME",
    "VMMATE_NT_QUEUE",
    "VMMATE_NT_WM",
    "VMMATE_NT_GDI",
    "VMMATE_NT_REG",
    "VMMATE_NT_NET",
    "VMMATE_NT_OFF",
    "VMMATE_NT_ONLY",
    // opt-in features, off by default (K4b: `io_done`, docs/designs/k4b-io-pipes-console.md)
    "VMMATE_NT_ON",
    "VMMATE_NT_FALLBACK",
    "VMMATE_NT_VERIFY",
    "VMMATE_NT_APCWAKE",
    "VMMATE_EXIT_PARK",
    "VMMATE_NT_APC",
    // `0`: a local completion port bound to a file is promoted instead of fed (k3-sync.md 5.1)
    "VMMATE_NT_PORTFEED",
    // K6 (docs/designs/k6-threads-signals.md): `1` Rust's host fault rules, `verify` both compared
    "VMMATE_NT_FAULT",
    // K6 slice 4: `1` the suspend (SIGUSR1) and exit (SIGQUIT) signal order in Rust, `verify` both
    "VMMATE_NT_SUSPEND",
    // K6d: `1` thread context views (ntdll.so context_to/from_server) in Rust, `verify` both
    "VMMATE_NT_CONTEXT",
    // K6e: `0` system APCs run in the SIGUSR1 handler wherever it interrupted (Wine's way)
    "VMMATE_NT_KAPC",
    "VMMATE_MSYNC_FAIL_MAP",
    // `0`: the x86 emulator leaves misaligned atomics of native code to Wine (the fault, STEAM-CEF
    // crates/vmmate-x86 jit/hostatomic.rs; kill switch for engine copies)
    "VMMATE_X86_HOST_ATOMIC",
    // vmmate idle tick (docs/designs/server-idle-tick.md): `0` keeps the wineserver's 16 ms
    // clock tick, `_DEBUG=1` lists the threads that keep it from parking
    "VMMATE_IDLE_TICK",
    "VMMATE_IDLE_TICK_DEBUG",
    // KUSER tick leeway (OPT-PLAT-RT): `1`..`8` ms of XNU leeway on the wineserver's
    // 15.6 ms KUSER_SHARED_DATA tick (a coalescable kqueue timer); unset or `0` keeps the 16 ms timeout
    "VMMATE_KUSER_TICK_LEEWAY_MS",
    // idle malloc relief (vmmate-nt relief.rs, docs/designs/footprint.md): `0` starts no relief
    // thread, `_LOG=1` logs each relief on stderr
    "VMMATE_MALLOC_RELIEF",
    "VMMATE_MALLOC_RELIEF_LOG",
];

/// Allowlisted variables whose values are lists of system-call names (vmmate-nt keeps up to
/// 512 bytes, `crates/vmmate-nt` config.rs `LIST_MAX`); every other value stays <= 16 bytes.
const ENGINE_ENV_LISTS: &[&str] = &[
    "VMMATE_NT_OFF",
    "VMMATE_NT_ONLY",
    // opt-in features, off by default (K4b: `io_done`, docs/designs/k4b-io-pipes-console.md)
    "VMMATE_NT_ON",
    "VMMATE_NT_FALLBACK",
    "VMMATE_NT_VERIFY",
];
const ENGINE_ENV_LIST_MAX: usize = 512;

/// Parse `{"env": {"WINEMSYNC": "1"}}`, keeping only allowlisted keys with short values.
pub fn parse_engine_manifest(text: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return vec![];
    };
    let mut out: Vec<(String, String)> = v["env"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(k, _)| ENGINE_ENV_ALLOWED.contains(&k.as_str()))
                .filter_map(|(k, v)| {
                    let max = if ENGINE_ENV_LISTS.contains(&k.as_str()) {
                        ENGINE_ENV_LIST_MAX
                    } else {
                        16
                    };
                    v.as_str()
                        .filter(|s| s.len() <= max)
                        .map(|s| (k.clone(), s.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// While a prefix is initialised, wineboot registers mscoree and mshtml, which would pop
/// up the Mono and Gecko installers and try the network; they are disabled for that step
/// only. At run time mscoree must stay enabled: Wine's loader needs it to map IL-only
/// assemblies, so every .NET (Core) app fails without it (compat suite: PowerShell).
/// Bases that need .NET Framework or an HTML engine get Wine Mono / Gecko installed
/// offline (scripts/base-full.sh); a base without them shows the installer prompt,
/// which `blocking_dialog` turns into a gap report instead of a hang.
///
/// winemenubuilder is off throughout (fix-ctl): it would make Mac menu entries and file
/// associations, which the sandbox denies anyway (mac-file-grants.md), and an app that saves
/// shortcuts while it quits (Firefox writes its Start menu links at exit) started two of them
/// plus their loaders, which kept the app's run alive past its window's close (compat-v1 smoke:
/// Firefox's processes still there 20 s after the close).
const INIT_DLL_OVERRIDES: &str = "mscoree,mshtml=;winemenubuilder.exe=d";
const RUN_DLL_OVERRIDES: &str = "winemenubuilder.exe=d";

/// Where vmmate.app keeps its engine, relative to the directory of the `vmmate` binary
/// (`vmmate.app/Contents/MacOS`); the engine has the usual `Contents/Resources/wine`
/// layout (docs/designs/packaging.md, scripts/package.sh).
pub const BUNDLED_ENGINE: &str = "../SharedSupport/engine";

/// The native reference engines, best first, under `~/.vmmate/engines` (the
/// native-only directive, 2026-10-16: no Rosetta engine is ever picked by default).
pub const NATIVE_REFERENCE_ENGINES: &[&str] = &["wine-arm64x-wow-ref1", "wine-arm64x-wow-dev"];

/// The engine used when `VMMATE_WINE_APP` is unset: the one bundled in the app holding
/// `exe` (symlinks resolved), if it has a wineserver; else the first native reference engine
/// installed under `engines` (`~/.vmmate/engines`); else the first one's path, which then
/// fails `engine_check` with a clear "no engine" error.
pub fn default_engine(exe: Option<&Path>, engines: &Path) -> PathBuf {
    let has_server = |e: &Path| e.join("Contents/Resources/wine/bin/wineserver").is_file();
    exe.and_then(|e| std::fs::canonicalize(e).ok())
        .as_deref()
        .and_then(Path::parent)
        .map(|d| d.join(BUNDLED_ENGINE))
        .filter(|e| has_server(e))
        .and_then(|e| std::fs::canonicalize(e).ok())
        .or_else(|| {
            NATIVE_REFERENCE_ENGINES
                .iter()
                .map(|n| engines.join(n).join("Wine.app"))
                .find(|e| has_server(e))
        })
        .unwrap_or_else(|| engines.join(NATIVE_REFERENCE_ENGINES[0]).join("Wine.app"))
}

/// Where engines are installed (`~/.vmmate/engines`, shared across `VMMATE_HOME` overrides).
pub(crate) fn engines_dir() -> PathBuf {
    vmmate_brand::data_root(&vmmate_brand::user_home()).join("engines")
}

impl OpenWine {
    /// `VMMATE_WINE_APP` points at the Wine .app bundle (default: the engine bundled in
    /// vmmate.app, else the native reference engine, `default_engine`).
    pub fn from_env(home: &Path) -> Self {
        let app = std::env::var_os("VMMATE_WINE_APP")
            .map(|p| vmmate_brand::real_path(PathBuf::from(p)))
            .unwrap_or_else(|| {
                default_engine(std::env::current_exe().ok().as_deref(), &engines_dir())
            });
        let manifest = std::fs::read_to_string(app.join("Contents/Resources/vmmate-engine.json"))
            .unwrap_or_default();
        Self {
            app,
            bases: home.join("bases"),
            prefixes: home.join("prefixes"),
            engine_env: parse_engine_manifest(&manifest),
            arch: parse_engine_arch(&manifest),
            data_roots: crate::dataroots::DataRoots::from_env(home),
        }
    }

    /// The checked data root of base `base`, if the mapping lists it (guards refused on a volume
    /// that ignores ownership: `dataroots::root_for_base`).
    fn base_root(&self, base: &str) -> Result<Option<crate::dataroots::Root>> {
        let Some(dr) = &self.data_roots else {
            return Ok(None);
        };
        // the input-guard record beside the bases (runtime::base_guard_path): an account base
        let guarded =
            std::fs::symlink_metadata(self.bases.join(".input-only").join(format!("{base}.json")))
                .is_ok();
        dr.root_for_base(base, guarded)
    }

    pub fn arch(&self) -> EngineArch {
        self.arch
    }

    fn wine_root(&self) -> PathBuf {
        self.app.join("Contents/Resources/wine")
    }

    /// Whether the engine's unix library `lib` (in its unix dir) contains `marker`: how the
    /// controller tells an engine patch that reads a controller variable is in. Read once per
    /// file and identity (path, size, mtime).
    fn unix_lib_names(&self, lib: &str, marker: &[u8]) -> bool {
        /// (file, size, mtime, marker, found)
        type Seen = (PathBuf, u64, i64, Vec<u8>, bool);
        static SEEN: std::sync::Mutex<Vec<Seen>> = std::sync::Mutex::new(Vec::new());
        use std::os::unix::fs::MetadataExt;
        if marker.is_empty() {
            return false;
        }
        let f = self
            .wine_root()
            .join("lib/wine")
            .join(self.arch.unix_dir())
            .join(lib);
        let Ok(m) = std::fs::metadata(&f) else {
            return false;
        };
        let Ok(mut seen) = SEEN.lock() else {
            return false;
        };
        if let Some(e) = seen
            .iter()
            .find(|e| e.0 == f && e.1 == m.size() && e.2 == m.mtime() && e.3 == marker)
        {
            return e.4;
        }
        let found = std::fs::read(&f)
            .map(|b| b.windows(marker.len()).any(|w| w == marker))
            .unwrap_or(false);
        seen.retain(|e| !(e.0 == f && e.3 == marker));
        seen.push((f, m.size(), m.mtime(), marker.to_vec(), found));
        found
    }

    fn cmd(&self, prefix: &Path, program: &str, args: Vec<OsString>, debug: &str) -> EngineCmd {
        self.cmd_with(prefix, program, args, debug, RUN_DLL_OVERRIDES)
    }

    fn cmd_with(
        &self,
        prefix: &Path,
        program: &str,
        args: Vec<OsString>,
        debug: &str,
        overrides: &str,
    ) -> EngineCmd {
        let page_4k = vmmate_brand::var_os(PAGE_4K);
        self.cmd_page(prefix, program, args, debug, overrides, page_4k.as_deref())
    }

    /// [`Self::cmd_with`] with the controller's `VMMATE_PAGE_4K` value given (tests).
    fn cmd_page(
        &self,
        prefix: &Path,
        program: &str,
        args: Vec<OsString>,
        debug: &str,
        overrides: &str,
        page_4k: Option<&std::ffi::OsStr>,
    ) -> EngineCmd {
        let mut env: Vec<(String, OsString)> = vec![
            ("WINEPREFIX".into(), prefix.as_os_str().to_os_string()),
            ("WINEDEBUG".into(), debug.into()),
            ("WINEDLLOVERRIDES".into(), overrides.into()),
            // engine patch 0002: windows without a Dock icon or focus stealing.
            ("VMMATE_AGENT".into(), "1".into()),
            // MSYS2/Cygwin: their pseudo-console path (a hidden console via
            // cygwin-console-helper, attached from forked children) hangs pipelines under
            // Wine; it only serves native console apps inside a terminal emulator.
            ("MSYS".into(), "disable_pcon".into()),
            ("CYGWIN".into(), "disable_pcon".into()),
        ];
        // (the wineserver's exit-code log, CX_WINE_USAGE_LOGFILE, is the spawner's: policy.rs
        // `exit_log`, ntexit.rs)
        env.extend(
            self.engine_env
                .iter()
                .map(|(k, v)| (k.clone(), OsString::from(v))),
        );
        apply_page_4k(&mut env, page_4k);
        if malloc_space_efficient() {
            env.push((MALLOC_SPACE_KEY.into(), "1".into()));
        }
        if let Some(caps) = gnutls_armv8(
            self.arch,
            vmmate_brand::var_os(GNUTLS_ARMV8_SWITCH).as_deref(),
        ) {
            env.push((GNUTLS_CPUID_OVERRIDE.into(), caps.into()));
        }
        EngineCmd {
            program: self.wine_root().join("bin").join(program),
            args,
            env,
        }
    }
}

/// 4 KiB pages on entitled native arm64 engines (patches-arm64/0012): the engine's
/// vmmate-engine.json turns them on, and `VMMATE_PAGE_4K=0|1` in the
/// controller's environment overrides the manifest for every engine process, for A/B runs. It used
/// to be applied only on the D3D paths (runtime.rs forward_d3d_profile), so a 16 KiB arm of any other
/// run kept the manifest's 4 KiB.
const PAGE_4K: &str = "VMMATE_PAGE_4K";

/// The controller's `VMMATE_PAGE_4K` value `v` over the manifest's in `env`: only `0` or `1`.
fn apply_page_4k(env: &mut Vec<(String, OsString)>, v: Option<&std::ffi::OsStr>) {
    let Some(v) = v.filter(|v| *v == "0" || *v == "1") else {
        return;
    };
    env.retain(|(k, _)| k != PAGE_4K);
    env.push((PAGE_4K.into(), v.to_os_string()));
}

/// libmalloc's space-efficient mode for every engine process, opt-in (`VMMATE_MALLOC_SPACE=1` in
/// the controller's environment): it returns start-up's freed-but-dirty pages (Notepad++'s process
/// 93 -> 80 MB, pwsh 270 -> 213 MiB) but costs CPU (pwsh +12 %, 7-Zip +8 % app CPU at load 4-10,
/// 12 interleaved runs each), so it is off by default.
const MALLOC_SPACE_KEY: &str = "MallocSpaceEfficient";

fn malloc_space_efficient() -> bool {
    vmmate_brand::var_os("VMMATE_MALLOC_SPACE").is_some_and(|v| v == "1")
}

/// GnuTLS's own ARMv8 AES-GCM, SHA-1/-256/-512 and PMULL code for the native arm64 engine, opt-in
/// (`VMMATE_GNUTLS_ARMV8=1` in the controller's environment) until its A/B. GnuTLS
/// 3.8 finds CPU features only through getauxval, elf_aux_info or OpenBSD's sysctl, so on macOS it
/// registers none of that code (SHA-384/512 then run as nettle's C); GNUTLS_CPUID_OVERRIDE hands it the
/// bits instead (lib/accelerated/aarch64/aarch64-common.h: AES 1<<2, SHA1 1<<3, SHA256 1<<4, PMULL 1<<5,
/// SHA512 1<<6), all of which every M1 has. 0x7c, not 0x7d: bit 0 is GnuTLS's EMPTY_SET (aarch64-common.c
/// capabilities_to_cpuid), which would switch everything off. x86 engines keep GnuTLS's own CPUID check.
const GNUTLS_ARMV8_SWITCH: &str = "VMMATE_GNUTLS_ARMV8";
const GNUTLS_CPUID_OVERRIDE: &str = "GNUTLS_CPUID_OVERRIDE";

fn gnutls_armv8(arch: EngineArch, switch: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    (arch == EngineArch::Arm64 && switch.is_some_and(|v| v == "1")).then_some("0x7c")
}

/// The variable that keeps the wineserver's and Wine's detached processes' stderr on the
/// starter's pipe (engine patch 0086 sends it to `wineserver.log` in the server directory when
/// stderr is a pipe, so that a shell pipeline's reader is not held open).
pub const KEEP_STDERR_ENV: &str = "VMMATE_KEEP_STDERR";

/// Every command whose stderr is one of the controller's log pumps (a run's or launch's engine
/// log, a warm session's log: logcap.rs, which drains and never waits for the pipe's end) keeps
/// the server's output there: msync's start lines, its map failures, the exit dump and
/// vmmate-server's messages. Set by the controller, never by an engine manifest (it is not in
/// `ENGINE_ENV_ALLOWED`): a helper whose stderr is read to its end must not get it.
fn keep_server_stderr(c: &mut EngineCmd) {
    c.env.retain(|(k, _)| k != KEEP_STDERR_ENV);
    c.env.push((KEEP_STDERR_ENV.into(), "1".into()));
}

pub fn valid_base_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(Error::InvalidArgument(format!(
            "base name must be 1-64 of [A-Za-z0-9_-], got {name:?}"
        )));
    }
    Ok(())
}

/// Whether winemagic.so can start: a driver built since the licence split (2026-10-19,
/// docs/designs/winemagic-boundary.md) loads the display core, libvmmate_display.dylib, from its
/// own directory at run time and stays off without it; an older one carries the core inside.
fn winemagic_core_present(unix: &Path) -> bool {
    if unix.with_file_name("libvmmate_display.dylib").is_file() {
        return true;
    }
    const NEEDLE: &[u8] = b"libvmmate_display.dylib";
    std::fs::read(unix).is_ok_and(|b| !b.windows(NEEDLE.len()).any(|w| w == NEEDLE))
}
impl Engine for OpenWine {
    fn name(&self) -> &'static str {
        "openwine"
    }

    fn install_root(&self) -> &Path {
        &self.app
    }

    fn z_drive(&self) -> Option<PathBuf> {
        None
    }

    fn base_dir(&self, base: &str) -> Result<PathBuf> {
        valid_base_name(base)?;
        if let Some(root) = self.base_root(base)? {
            let p = root.bases()?.join(base);
            // a real folder: a link there (anyone can plant one on a noowners volume) is refused
            if std::fs::symlink_metadata(&p).is_ok() {
                crate::dataroots::real_dir(&p)?;
            }
            if !p.join("system.reg").is_file() {
                return Err(Error::NotFound(format!(
                    "base {base:?} on data root {} (create it with base_create, or vmmate base-move it there)",
                    root.name
                )));
            }
            crate::dataroots::refuse_account(
                &root,
                base,
                crate::dataroots::is_account_base(base, &[], false, Some(&p)),
            )?;
            return Ok(p);
        }
        let p = self.bases.join(base);
        if !p.join("system.reg").is_file() {
            return Err(Error::NotFound(format!(
                "base {base:?} (create it with base_create)"
            )));
        }
        Ok(p)
    }

    fn bases_root(&self) -> Option<PathBuf> {
        Some(self.bases.clone())
    }

    fn base_parent(&self, base: &str) -> Result<Option<PathBuf>> {
        valid_base_name(base)?;
        match self.base_root(base)? {
            // a base is built by booting it (base_create/refresh/snapshot): never on removable
            // media; vmmate base-move puts a finished base there
            Some(root) => {
                root.refuse_engine()?;
                Ok(Some(root.bases()?))
            }
            None => Ok(Some(self.bases.clone())),
        }
    }

    fn new_env_dir(&self, env_id: &str, base: &str) -> Result<(PathBuf, Option<String>)> {
        match self.base_root(base)? {
            Some(root) => {
                root.refuse_engine()?;
                Ok((root.env_dir(env_id)?, Some(root.name)))
            }
            None => Ok((self.prefixes.join(env_id), None)),
        }
    }

    fn data_root_env_dir(&self, env_id: &str, root: &str) -> Result<PathBuf> {
        let Some(dr) = &self.data_roots else {
            return Err(Error::NotFound(format!(
                "environment {env_id} is on data root {root} and {} is not set: its prefix is never looked for anywhere else",
                crate::dataroots::SWITCH
            )));
        };
        let root = dr.root(root)?;
        root.refuse_engine()?;
        root.env_dir(env_id)
    }

    fn data_roots(&self) -> Option<&crate::dataroots::DataRoots> {
        self.data_roots.as_ref()
    }

    fn configures_services(&self) -> bool {
        true
    }

    fn env_dir(&self, env_id: &str) -> PathBuf {
        self.prefixes.join(env_id)
    }

    fn run_cmd(
        &self,
        _env_id: &str,
        env_dir: &Path,
        exe_dos: &str,
        args: &[OsString],
    ) -> EngineCmd {
        let mut a: Vec<OsString> = vec![exe_dos.into()];
        a.extend(args.iter().cloned());
        let mut c = self.cmd(env_dir, "wine", a, "-all,err+all");
        keep_server_stderr(&mut c);
        c
    }

    fn exec_cmd(&self, env_dir: &Path, exe_dos: &str, args: &[OsString]) -> EngineCmd {
        let mut a: Vec<OsString> = vec![exe_dos.into()];
        a.extend(args.iter().cloned());
        self.cmd(env_dir, "wine", a, "-all")
    }

    fn clipboard_direction_gate(&self) -> bool {
        // the Mac driver of an engine with the clipboard gate names VMMATE_DEVICES (engine patch
        // 0151, "winemac Mac clipboard only with the clipboard grant")
        self.unix_lib_names("winemac.so", b"VMMATE_DEVICES")
    }

    fn game_loader_gate(&self) -> bool {
        self.wine_root()
            .join("lib/wine/aarch64-unix/wine-game")
            .is_file()
    }

    fn hive_snapshot_tools(&self) -> Option<crate::hivesnap::Tools> {
        let root = self.wine_root();
        let server = root.join("bin/vmmate-server");
        let nls = root.join("share/wine/nls/l_intl.nls");
        (server.is_file() && nls.is_file()).then(|| crate::hivesnap::Tools {
            server,
            nls,
            engine_root: self.app.clone(),
        })
    }

    fn roots_file_gate(&self) -> bool {
        // crypt32's unix library of an engine with the roots-file patch names VMMATE_ROOTS_FILE
        // (engine patch 0154, "crypt32 roots from the controller's file")
        self.unix_lib_names("crypt32.so", b"VMMATE_ROOTS_FILE")
    }

    fn display_driver(&self) -> Option<(PathBuf, PathBuf)> {
        let lib = self.wine_root().join("lib/wine");
        let unix = lib.join(self.arch.unix_dir()).join("winemagic.so");
        if !winemagic_core_present(&unix) {
            return None;
        }
        if self.arch == EngineArch::Arm64 {
            // The 32-bit slot: the i386 driver of a WoW64 engine (arm64-wine.md section 10), else
            // the same driver (an arm64 prefix without an i386 side has no syswow64).
            let a64 = lib.join("aarch64-windows/winemagic.drv");
            let x86 = lib.join("i386-windows/winemagic.drv");
            let x86 = if x86.is_file() { x86 } else { a64.clone() };
            return (a64.is_file() && unix.is_file()).then_some((a64, x86));
        }
        let (x64, x86) = (
            lib.join("x86_64-windows/winemagic.drv"),
            lib.join("i386-windows/winemagic.drv"),
        );
        (x64.is_file() && x86.is_file() && unix.is_file()).then_some((x64, x86))
    }

    fn builtin_dll_dir(&self, x64: bool) -> Option<PathBuf> {
        let arch = match (x64, self.arch) {
            (true, a) => a.pe64_dir(),
            (false, EngineArch::X86_64) => "i386-windows",
            // a WoW64 engine's i386 side (arm64-wine.md section 10); None without one
            (false, EngineArch::Arm64) => "i386-windows",
        };
        let d = self.wine_root().join("lib/wine").join(arch);
        d.is_dir().then_some(d)
    }

    fn init_cmd(&self, prefix: &Path) -> Option<EngineCmd> {
        Some(self.cmd_with(
            prefix,
            "wine",
            vec!["wineboot".into(), "--init".into()],
            "-all,err+all",
            INIT_DLL_OVERRIDES,
        ))
    }

    fn wait_cmd(&self, env_dir: &Path) -> Option<EngineCmd> {
        Some(self.cmd(env_dir, "wineserver", vec!["-w".into()], "-all"))
    }

    fn stop_cmd(&self, env_dir: &Path) -> EngineCmd {
        self.cmd(env_dir, "wineserver", vec!["-k".into()], "-all")
    }

    fn server_cmd(&self, env_dir: &Path, persist_s: u64) -> Option<EngineCmd> {
        let mut c = self.cmd(
            env_dir,
            "wineserver",
            vec![format!("-p{persist_s}").into()],
            "-all",
        );
        keep_server_stderr(&mut c);
        Some(c)
    }

    fn blocking_dialog(&self, windows: &serde_json::Value) -> Option<String> {
        windows.as_array()?.iter().find_map(|w| {
            let title = w.get("title")?.as_str()?;
            // Older engines caption the appwiz prompts "Wine Mono/Gecko Installer"; the
            // vmmate wording patch (engine/patches/0239) renames them.
            const PROMPTS: [&str; 6] = [
                "Mono Installer",
                "Gecko Installer",
                "vmmate .NET runtime",
                "vmmate HTML engine",
                "VMMate .NET runtime",
                "VMMate HTML engine",
            ];
            PROMPTS.iter().any(|p| title.contains(p)).then(|| {
                format!("This Windows environment is asking to install a component ({title:?}). VMMate does not download at run time; add the component to the base with a recipe.")
            })
        })
    }

    fn native_arm64(&self) -> bool {
        self.arch == EngineArch::Arm64
    }

    fn has_desktop_display(&self) -> bool {
        self.arch != EngineArch::Arm64
            || self
                .wine_root()
                .join("lib/wine")
                .join(self.arch.unix_dir())
                .join("winemac.so")
                .is_file()
    }

    fn check(&self) -> Result<()> {
        let wine = self.wine_root().join("bin/wine");
        if !wine.is_file() {
            return Err(Error::EngineMissing(format!(
                "Wine not found at {} (set VMMATE_WINE_APP)",
                wine.display()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnutls_armv8_only_on_the_native_engine_with_the_switch() {
        let on = std::ffi::OsStr::new("1");
        assert_eq!(gnutls_armv8(EngineArch::Arm64, Some(on)), Some("0x7c"));
        assert_eq!(gnutls_armv8(EngineArch::Arm64, None), None);
        assert_eq!(
            gnutls_armv8(EngineArch::Arm64, Some(std::ffi::OsStr::new("0"))),
            None
        );
        assert_eq!(gnutls_armv8(EngineArch::X86_64, Some(on)), None);
        let caps = u32::from_str_radix(
            gnutls_armv8(EngineArch::Arm64, Some(on))
                .unwrap()
                .trim_start_matches("0x"),
            16,
        );
        assert_eq!(caps.unwrap() & 1, 0, "bit 0 is GnuTLS's EMPTY_SET");
    }

    #[test]
    fn winemagic_needs_its_core_only_when_split() {
        let t = std::env::temp_dir().join(format!("vmmate-wm-core-{}", std::process::id()));
        std::fs::create_dir_all(&t).unwrap();
        let so = t.join("winemagic.so");
        // a driver from before the split carries the core
        std::fs::write(&so, b"\xcf\xfa\xed\xfe static core").unwrap();
        assert!(winemagic_core_present(&so));
        // a split driver names the core it loads: off without it, on with it
        std::fs::write(&so, b"\xcf\xfa\xed\xfe /libvmmate_display.dylib").unwrap();
        assert!(!winemagic_core_present(&so));
        std::fs::write(t.join("libvmmate_display.dylib"), b"core").unwrap();
        assert!(winemagic_core_present(&so));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn bundled_engine_is_the_default_inside_the_app() {
        let t = std::env::temp_dir().join(format!("vmm-bundled-engine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let macos = t.join("vmmate.app/Contents/MacOS");
        let wine = t.join("vmmate.app/Contents/SharedSupport/engine/Contents/Resources/wine");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::write(macos.join("vmmate"), b"").unwrap();
        let engines = t.join("engines");
        let fallback = engines.join("wine-arm64x-wow-ref1/Wine.app");
        let e = |exe: Option<&Path>| default_engine(exe, &engines);
        // No engine in the bundle (or no wineserver) and no native engine installed: the
        // native reference's path (engine_check then reports it missing).
        assert_eq!(e(Some(&macos.join("vmmate"))), fallback);
        std::fs::create_dir_all(wine.join("bin")).unwrap();
        assert_eq!(e(Some(&macos.join("vmmate"))), fallback);
        // A native dev engine installed: picked when ref1 is not.
        let dev = engines.join("wine-arm64x-wow-dev/Wine.app");
        std::fs::create_dir_all(dev.join("Contents/Resources/wine/bin")).unwrap();
        std::fs::write(dev.join("Contents/Resources/wine/bin/wineserver"), b"").unwrap();
        assert_eq!(e(None), dev);
        std::fs::write(wine.join("bin/wineserver"), b"").unwrap();
        let want =
            std::fs::canonicalize(t.join("vmmate.app/Contents/SharedSupport/engine")).unwrap();
        assert_eq!(e(Some(&macos.join("vmmate"))), want);
        // Through a symlink to the binary (e.g. on PATH), the same engine.
        std::os::unix::fs::symlink(macos.join("vmmate"), t.join("vmmate")).unwrap();
        assert_eq!(e(Some(&t.join("vmmate"))), want);
        std::fs::remove_dir_all(&t).unwrap();
    }

    fn ow() -> OpenWine {
        OpenWine {
            app: "/W.app".into(),
            bases: "/h/bases".into(),
            prefixes: "/h/prefixes".into(),
            engine_env: vec![],
            arch: EngineArch::X86_64,
            data_roots: None,
        }
    }

    #[test]
    fn the_game_loader_gate_needs_the_wine_game_link() {
        let t = std::env::temp_dir().join(format!("vmm-gm1-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let unix = t.join("W.app/Contents/Resources/wine/lib/wine/aarch64-unix");
        let real = unix.join("wine-game.app/Contents/MacOS/wine");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        let e = OpenWine {
            app: t.join("W.app"),
            ..ow()
        };
        assert!(!e.game_loader_gate());
        // the bundle alone (no link): Game Mode cannot apply, so no services
        std::fs::write(&real, b"").unwrap();
        assert!(!e.game_loader_gate());
        std::os::unix::fs::symlink("nowhere", unix.join("wine-game")).unwrap();
        assert!(!e.game_loader_gate());
        std::fs::remove_file(unix.join("wine-game")).unwrap();
        std::os::unix::fs::symlink("wine-game.app/Contents/MacOS/wine", unix.join("wine-game"))
            .unwrap();
        assert!(e.game_loader_gate());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn engine_arch_from_manifest() {
        assert_eq!(
            parse_engine_arch(r#"{"arch":"arm64","env":{}}"#),
            EngineArch::Arm64
        );
        assert_eq!(
            parse_engine_arch(r#"{"env":{"WINEMSYNC":"1"}}"#),
            EngineArch::X86_64
        );
        assert_eq!(parse_engine_arch(""), EngineArch::X86_64);
        let mut e = ow();
        e.arch = EngineArch::Arm64;
        // Nothing exists under /W.app: both lookups report nothing rather than an x86
        // path for an arm64 engine.
        assert!(e.builtin_dll_dir(false).is_none());
        assert!(e.display_driver().is_none());
        // no winemac.so under /W.app: no visible desktop on the arm64 engine; x86_64 always
        assert!(!e.has_desktop_display() && ow().has_desktop_display());
        assert_eq!(EngineArch::Arm64.pe64_dir(), "aarch64-windows");
        assert!(e.native_arm64() && !ow().native_arm64());
    }

    #[test]
    fn engine_manifest_is_allowlisted() {
        let m = parse_engine_manifest(
            r#"{"env": {"WINEMSYNC": "1", "WINEPREFIX": "/", "DYLD_INSERT_LIBRARIES": "/x.dylib", "WINEESYNC": "0"}}"#,
        );
        assert_eq!(
            m,
            vec![
                ("WINEESYNC".to_string(), "0".to_string()),
                ("WINEMSYNC".to_string(), "1".to_string())
            ]
        );
        assert!(parse_engine_manifest("not json").is_empty());
        // vmmate-nt's switches: lists may be long, other values stay short; no paths
        let long = ["NtQueryInformationFile"; 20].join(",");
        let m2 = parse_engine_manifest(&format!(
            r#"{{"env": {{"VMMATE_NT_OFF": "{long}", "VMMATE_NT_TIME": "0", "VMMATE_NT": "{long}", "VMMATE_NT_STATS": "/tmp"}}}}"#
        ));
        assert_eq!(
            m2,
            vec![
                ("VMMATE_NT_OFF".to_string(), long.clone()),
                ("VMMATE_NT_TIME".to_string(), "0".to_string())
            ]
        );
        let mut e = ow();
        e.engine_env = m;
        let c = e.run_cmd("id", Path::new("/p"), "C:\\a.exe", &[]);
        assert!(c.env.contains(&("WINEMSYNC".into(), "1".into())));
        assert_eq!(c.env.iter().filter(|(k, _)| k == "WINEPREFIX").count(), 1);
    }

    #[test]
    fn engine_manifest_accepts_allowlisted_vmmate_keys() {
        let m = parse_engine_manifest(
            r#"{"env": {"VMMATE_BATCH": "0", "VMMATE_PAGE_4K": "1", "VMMATE_NT_STATS": "/tmp", "VMMATE_": "1"}}"#,
        );
        assert_eq!(
            m,
            vec![
                ("VMMATE_BATCH".to_string(), "0".to_string()),
                ("VMMATE_PAGE_4K".to_string(), "1".to_string())
            ]
        );
    }

    /// The controller's VMMATE_PAGE_4K reaches a plain run (no D3D override)
    /// over the manifest's value, once; other values leave the manifest's.
    #[test]
    fn page_4k_switch_reaches_every_run_over_the_manifest() {
        use std::ffi::OsStr;
        let page = |env: &[(String, OsString)]| -> Vec<OsString> {
            env.iter()
                .filter(|(k, _)| k == PAGE_4K)
                .map(|(_, v)| v.clone())
                .collect()
        };
        let mut e = ow();
        e.engine_env = vec![(PAGE_4K.into(), "1".into())];
        let cmd = |v: Option<&str>| {
            e.cmd_page(
                Path::new("/p"),
                "wine",
                vec![],
                "-all",
                RUN_DLL_OVERRIDES,
                v.map(OsStr::new),
            )
        };
        for v in ["0", "1"] {
            let c = cmd(Some(v));
            assert!(
                !c.env.iter().any(|(k, _)| k == "VMMATE_D3D_LOG"),
                "no D3D override"
            );
            assert_eq!(page(&c.env), vec![OsString::from(v)], "{v}");
        }
        for bad in ["", "2", "10", " 0", "yes"] {
            assert_eq!(
                page(&cmd(Some(bad)).env),
                vec![OsString::from("1")],
                "{bad:?}"
            );
        }
        assert_eq!(page(&cmd(None).env), vec![OsString::from("1")]);
    }

    #[test]
    fn base_names_are_strict() {
        for bad in ["", "../x", "a/b", "a b", ".x", &"x".repeat(65)] {
            assert!(valid_base_name(bad).is_err(), "{bad:?}");
        }
        assert!(valid_base_name("win64-base_1").is_ok());
    }

    #[test]
    fn commands_carry_prefix_and_disable_mono_gecko() {
        let c = ow().run_cmd(
            "id",
            Path::new("/h/prefixes/id"),
            "C:\\a.exe",
            &["x".into()],
        );
        assert_eq!(
            c.program,
            PathBuf::from("/W.app/Contents/Resources/wine/bin/wine")
        );
        assert_eq!(
            c.args,
            vec![OsString::from("C:\\a.exe"), OsString::from("x")]
        );
        assert!(
            c.env
                .contains(&("WINEPREFIX".into(), "/h/prefixes/id".into()))
        );
        assert!(
            c.env
                .contains(&("WINEDLLOVERRIDES".into(), "winemenubuilder.exe=d".into()))
        );
        let k = ow().stop_cmd(Path::new("/h/prefixes/id"));
        assert!(k.program.ends_with("bin/wineserver"));
        let i = ow().init_cmd(Path::new("/h/bases/.tmp")).unwrap();
        assert!(i.env.contains(&(
            "WINEDLLOVERRIDES".into(),
            "mscoree,mshtml=;winemenubuilder.exe=d".into()
        )));
        assert_eq!(
            i.args,
            vec![OsString::from("wineboot"), OsString::from("--init")]
        );
    }

    #[test]
    fn server_stderr_stays_on_the_log_pump_only_for_runs_and_sessions() {
        // A run's, launch's or session's server keeps the pumped stderr ...
        let keep = (KEEP_STDERR_ENV.to_string(), OsString::from("1"));
        let p = Path::new("/h/prefixes/id");
        let r = ow().run_cmd("id", p, "C:\\a.exe", &[]);
        assert_eq!(r.env.iter().filter(|e| **e == keep).count(), 1);
        assert!(ow().server_cmd(p, 90).unwrap().env.contains(&keep));
        // ... a manifest cannot set or unset it ...
        let m = parse_engine_manifest(r#"{"env": {"VMMATE_KEEP_STDERR": "0"}}"#);
        assert!(m.is_empty(), "{m:?}");
        // ... and helpers, the stop and the prefix init (whose stderr may be read to its end)
        // keep 0086's wineserver.log
        let no = |c: EngineCmd| !c.env.iter().any(|(k, _)| k == KEEP_STDERR_ENV);
        assert!(no(ow().exec_cmd(p, "C:\\h.exe", &[])));
        assert!(no(ow().stop_cmd(p)));
        assert!(no(ow().init_cmd(p).unwrap()));
    }

    #[test]
    fn installer_prompts_are_blocking() {
        for t in [
            "Wine Mono Installer",
            "Wine Gecko Installer",
            "vmmate .NET runtime",
            "vmmate HTML engine",
            "VMMate .NET runtime",
            "VMMate HTML engine",
        ] {
            let w = serde_json::json!([{ "title": t }]);
            assert!(ow().blocking_dialog(&w).is_some(), "{t}");
        }
        assert!(
            ow().blocking_dialog(&serde_json::json!([{"title": "vmmate fixture"}]))
                .is_none()
        );
    }

    fn dr_probe(p: &Path) -> std::io::Result<crate::dataroots::Volume> {
        let mut v = crate::dataroots::probe_volume(p)?;
        v.free = u64::MAX / 2;
        v.ignore_ownership = p.to_string_lossy().contains("noowners");
        v.removable = p.to_string_lossy().contains("usb");
        Ok(v)
    }

    /// The data-root glue (dataroots.rs): mapped bases and their environments on the root, the
    /// rest in the home; account bases refused where ownership is ignored; the switch off never
    /// resolves a data-root environment.
    #[test]
    fn data_roots_glue() {
        let t = crate::policy::real_path(&std::env::temp_dir())
            .join(format!("dr1 ow {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let x9 = t.join("USB Disk 1TB/vmmate");
        let nx = t.join("noowners/vmmate");
        for d in [&x9, &nx] {
            std::fs::create_dir_all(d).unwrap();
        }
        let file = t.join("data-roots.json");
        std::fs::write(
            &file,
            serde_json::to_vec(&serde_json::json!({
                "roots": {"x9": x9, "nx": nx},
                "bases": {"games": "x9", "steamish": "nx", "plain-nx": "nx", "guarded": "nx"}
            }))
            .unwrap(),
        )
        .unwrap();
        let mut w = ow();
        w.bases = t.join("home/bases");
        w.prefixes = t.join("home/prefixes");
        w.data_roots = Some(crate::dataroots::DataRoots::with_probe(file, dr_probe));
        assert_eq!(w.base_parent("games").unwrap(), Some(x9.join("bases")));
        assert_eq!(w.base_parent("other").unwrap(), Some(t.join("home/bases")));
        assert!(
            matches!(w.base_dir("games"), Err(Error::NotFound(m)) if m.contains("data root x9"))
        );
        std::fs::create_dir_all(x9.join("bases/games")).unwrap();
        std::fs::write(x9.join("bases/games/system.reg"), b"r").unwrap();
        assert_eq!(w.base_dir("games").unwrap(), x9.join("bases/games"));
        let (d, r) = w.new_env_dir("00000000000000e1", "games").unwrap();
        assert_eq!(
            (d, r.as_deref()),
            (x9.join("prefixes/00000000000000e1"), Some("x9"))
        );
        let (d, r) = w.new_env_dir("00000000000000e1", "other").unwrap();
        assert_eq!((d, r), (t.join("home/prefixes/00000000000000e1"), None));
        assert_eq!(
            w.data_root_env_dir("00000000000000e1", "x9").unwrap(),
            x9.join("prefixes/00000000000000e1")
        );
        // account bases: by name, by input guard, by a store client inside
        assert!(matches!(
            w.base_parent("steamish"),
            Err(Error::PolicyViolation(_))
        ));
        assert!(w.base_parent("plain-nx").is_ok());
        std::fs::create_dir_all(t.join("home/bases/.input-only")).unwrap();
        std::fs::write(t.join("home/bases/.input-only/guarded.json"), b"[]").unwrap();
        assert!(matches!(
            w.base_parent("guarded"),
            Err(Error::PolicyViolation(_))
        ));
        let client = nx.join("bases/plain-nx/drive_c/Program Files (x86)/Battle.net");
        std::fs::create_dir_all(&client).unwrap();
        std::fs::write(nx.join("bases/plain-nx/system.reg"), b"r").unwrap();
        assert!(matches!(
            w.base_dir("plain-nx"),
            Err(Error::PolicyViolation(_))
        ));
        // unplugged
        std::fs::rename(t.join("USB Disk 1TB"), t.join("away")).unwrap();
        assert!(
            matches!(w.base_dir("games"), Err(Error::NotFound(m)) if m.contains("not mounted"))
        );
        assert!(w.new_env_dir("00000000000000e2", "games").is_err());
        assert!(!t.join("home/prefixes").exists());
        // removable media: the base resolves (storage, base-move), nothing boots or clones there
        let usb = t.join("usb/vmmate");
        std::fs::create_dir_all(usb.join("bases/stored")).unwrap();
        std::fs::write(usb.join("bases/stored/system.reg"), b"r").unwrap();
        let file = t.join("usb.json");
        std::fs::write(
            &file,
            serde_json::to_vec(
                &serde_json::json!({"roots": {"usb": usb}, "bases": {"stored": "usb"}}),
            )
            .unwrap(),
        )
        .unwrap();
        w.data_roots = Some(crate::dataroots::DataRoots::with_probe(file, dr_probe));
        assert_eq!(w.base_dir("stored").unwrap(), usb.join("bases/stored"));
        for e in [
            w.base_parent("stored").unwrap_err(),
            w.new_env_dir("00000000000000e3", "stored").unwrap_err(),
            w.data_root_env_dir("00000000000000e3", "usb").unwrap_err(),
        ] {
            assert!(
                matches!(&e, Error::PolicyViolation(m) if m.contains("removable")),
                "{e}"
            );
        }
        assert!(!usb.join("prefixes").exists());
        // the switch off
        w.data_roots = None;
        let e = w.data_root_env_dir("00000000000000e1", "x9").unwrap_err();
        assert!(e.to_string().contains(crate::dataroots::SWITCH), "{e}");
        assert!(matches!(w.base_dir("games"), Err(Error::NotFound(_))));
        std::fs::remove_dir_all(&t).unwrap();
    }
}
