//! Partial Rust replacements of Windows DLLs in environments (docs/designs/
//! wine-exit.md §9): a module set built by `scripts/build-module.py <module>` (front DLL under the
//! system name, the Rust implementation per face, Wine's own module as `<module>_wine.dll`) copied
//! into system32/syswow64 of a stopped environment, with HKCU\Software\Wine\DllOverrides
//! `<module>=native,builtin` (Wine would otherwise load its builtin over the system32 file).
//!
//! Each set has its switch; first: gdi32 (Uniscribe on crates/vmmate-text), on by default since
//! the compat-v1 A/B; `VMMATE_TEXT=0` turns it
//! off. The C runtime (ucrtbase + msvcrt, crates/vmmate-crt) is on by default
//! (compat-v1 A/B); `VMMATE_CRT=0` turns it off. dsound (`VMMATE_AUDIO`) is on
//! by default (its opt-out `=0` also reaches every engine process:
//! policy.rs). Lane flips (2026-11-03) put the rest behind one shared flip arm, `VMMATE_FLIPS`
//! ([`Rollout`]): the GDI engine (`VMMATE_GDI`, `VMMATE_GDI_DC`, engine-process [`FLAGS`]) is
//! flipped on, and bcrypt (`VMMATE_CRYPTO`) for AES and the hashes (BC2, [`crypto_scope`]); the xinput sets
//! (`VMMATE_INPUT`) are candidates, on with `=1` or `VMMATE_FLIPS=next` until the flip A/B has run; WIC (`VMMATE_WIC`) is
//! flipped on. Each component's own `=0` / `=1` wins over the arm. bcrypt has no process
//! switch of its own: the controller sends every bcrypt export to Wine (`VMMATE_BCRYPT_WINE=*`,
//! policy.rs) in processes where CRYPTO is off, so an environment whose set came from a
//! `next` run follows the switch without a reset. Switched off, an environment that has the set gets Wine's module back and the
//! override removed (an override somebody else set stays, and so does our exact line when the
//! environment has no set of ours: winetricks' vcrun2015+ writes it).
//!
//! The set's `<module>_wine.dll` must be the engine's own module, byte for byte: the front's
//! export table is that module's, and Wine's gdi32 must match the engine's win32u. A set built
//! for another engine is not installed (`reason` says so; rebuild it with `--engine`). Only the
//! files the set's manifest names are copied, each checked against its sha256, the front last.
//! The engine's modules are stamped in the environment (`.vmmate-rustmods-<module>.json`): a cold
//! start after an engine reinstall installs the set again, or takes it out when it no longer
//! matches ([`refresh`]). An override of the module somebody else set wins (`enabled` false), and
//! so does a native module under the system name (vcredist's ucrtbase.dll: the set is not
//! installed, the environment is left as it is).
//!
//! Where sets come from: `VMMATE_MODULES` (a directory of `<module>/manifest.json` sets), the app
//! bundle's `Contents/Resources/windows/modules`, or the dev build `target/modules` (the
//! controller binary in `target/<profile>/`).

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

const OVERRIDES: &str = "Software\\\\Wine\\\\DllOverrides";

/// A module set the controller knows.
pub struct Set {
    /// The Windows module (`gdi32`).
    pub module: &'static str,
    /// The switch's name after `VMMATE_`.
    pub switch: &'static str,
    /// What the set does while its own switch is neither `1` nor `0`.
    pub rollout: Rollout,
}

/// A component's default while its own switch (`VMMATE_<switch>`) is neither `1` nor `0`, the
/// component's kill switch / opt-in, which always wins. `Flip` and `Next` follow the shared flip
/// arm `VMMATE_FLIPS` (lane flips, 2026-11-03): unset or any other value, the
/// flipped components are on and the candidates off (the product default); `0`, all of them off
/// (the old defaults: the B arm of the flip A/B, and one switch that undoes the whole flip);
/// `next`, the candidates on too (the A arm: flipped + candidates, one 78-app A/B for all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rollout {
    /// On for good (an earlier flip whose A/B is done: TEXT, CRT, AUDIO).
    On,
    /// Off for good (opt-in with `=1`: blocked components).
    Off,
    /// Flipped to default-on: on unless `VMMATE_FLIPS=0`.
    Flip,
    /// Flip candidate: off unless `VMMATE_FLIPS=next` (green module evidence, app A/B pending).
    Next,
}

/// The flip arm a `VMMATE_FLIPS` value selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm {
    /// Unset or `1`: the product default.
    Default,
    /// `0`: every flipped component at its old default.
    Off,
    /// `next`: the candidates on too.
    Next,
}

impl Arm {
    /// The arm of a value (trimmed). An unknown value fails safe: [`Arm::Off`], the old
    /// defaults, never a silent product default for a typo in an A/B arm.
    pub fn of(v: Option<&str>) -> Self {
        match v.map(str::trim) {
            None | Some("") | Some("1") => Arm::Default,
            Some("next") => Arm::Next,
            _ => Arm::Off,
        }
    }

    /// The controller's arm (`VMMATE_FLIPS`). The first read of a set
    /// value logs the effective arm once, with a warning for an unknown value.
    pub fn current() -> Self {
        let v = var("FLIPS");
        let arm = Arm::of(v.as_deref());
        if let Some(v) = &v {
            static LOGGED: std::sync::Once = std::sync::Once::new();
            LOGGED.call_once(|| {
                let t = v.trim();
                if !matches!(t, "" | "0" | "1" | "next") {
                    eprintln!(
                        "vmmate: unknown VMMATE_FLIPS={t:?} (known: 0, 1, next): flips off, the old defaults"
                    );
                }
                eprintln!("vmmate: flip arm VMMATE_FLIPS={t:?}: {arm:?}");
            });
        }
        arm
    }
}

impl Rollout {
    /// On or off for the flip arm's value (`VMMATE_FLIPS`, [`Arm::of`]).
    pub fn on_for(self, arm: Option<&str>) -> bool {
        self.on_in(Arm::of(arm))
    }

    /// On or off in `arm`.
    pub fn on_in(self, arm: Arm) -> bool {
        match self {
            Rollout::On => true,
            Rollout::Off => false,
            Rollout::Flip => arm != Arm::Off,
            Rollout::Next => arm == Arm::Next,
        }
    }

    /// [`Rollout::on_for`] the controller's `VMMATE_FLIPS`.
    pub fn on(self) -> bool {
        self.on_in(Arm::current())
    }
}

/// Engine-process switches that are not module sets: the controller passes each into every
/// engine process as `VMMATE_<switch>=1|0` ([`PROCESS_SWITCHES`], policy.rs), where the engine
/// reads it. GDI: the Rust DIB engine's primitives (engine patch 0216, crates/vmmate-gdi);
/// GDI_DC: its DC and object tables (patch 0217). Flipped by lane flips (2026-11-03) on Wine's
/// gdi32 tests 28/28, wine-share 56.1 -> 53.8 % (5 GDI workloads x 3, r28 dylib) and the
/// compat-v1 A/Bs (wx4e dylib 78/78 0 verdict changes; r28 dylib 45 pairs 0 regressions).
/// CRT2: the second-phase families in the msvcrt and ucrtbase sets (strtod, strtol, qsort, scanf, time,
/// math; crates/vmmate-crt crt2.rs), read by those modules in each process; opt-in, no app A/B yet.
/// WIC_GUARD: the windowscodecs set's guard-only level (docs/designs/wic-guard-only.md): the set is
/// installed ([`Set::wanted`]) and its factory only screens headers before Wine's decoders, unless
/// VMMATE_WIC=1 asks for the whole module. Flipped on the guard-level 25-app panel
/// 23ebca638d (0 improved, 0 regressed, 25 same), wicg s6 PASS and wic s7 FULL PASS on ef11331ce;
/// VMMATE_WIC_GUARD=0 (or VMMATE_FLIPS=0) off.
pub const FLAGS: &[(&str, Rollout)] = &[
    ("GDI", Rollout::Flip),
    ("GDI_DC", Rollout::Flip),
    ("CRT2", Rollout::Flip),
    ("WIC_GUARD", Rollout::Flip),
];

/// The sets, in install order.
pub const SETS: &[Set] = &[
    Set {
        module: "gdi32",
        switch: "TEXT",
        rollout: Rollout::On, // opt-out VMMATE_TEXT=0
    },
    // the C runtime in Rust (crates/vmmate-crt behind vmmate-ucrtbase / vmmate-msvcrt):
    // memory, string, case-insensitive, bsearch and the printf family on the aarch64 and ARM64EC faces
    // (no i386 face: the emulator binds i386 CRT calls natively)
    Set {
        module: "ucrtbase",
        switch: "CRT",
        rollout: Rollout::On, // opt-out VMMATE_CRT=0
    },
    Set {
        module: "msvcrt",
        switch: "CRT",
        rollout: Rollout::On, // opt-out VMMATE_CRT=0
    },
    // the versioned C runtimes on vmmate-crt (crates/vmmate-msvcr1x0,
    // docs/designs/crt-complete.md §7): each module answers in its own _MSVCR_VER's form; every
    // export declines to Wine's copy unless VMMATE_VCRT=1 reaches the process (PROCESS_SWITCHES).
    // Opt-in: crate and Linux Wine tests only, no engine or app run yet. VMMATE_VCRT=2: on, and
    // the installed modules also in HKLM KnownDLLs ([`sync_known_dlls`]), so app-local copies give way
    Set {
        module: "msvcr100",
        switch: "VCRT",
        rollout: Rollout::Flip,
    },
    Set {
        module: "msvcr110",
        switch: "VCRT",
        rollout: Rollout::Flip,
    },
    Set {
        module: "msvcr120",
        switch: "VCRT",
        rollout: Rollout::Flip,
    },
    Set {
        module: "vcruntime140",
        switch: "VCRT",
        rollout: Rollout::Flip,
    },
    // XInput on the pad table (crates/vmmate-xinput), opt-in VMMATE_INPUT=1 (default
    // off: the input compat A/B has not run): the
    // modules read the table only with VMMATE_INPUT=1 in their process, and decline to Wine's copy
    // without it or without a running vmmate-pads service (pads.rs: only with the environment's
    // controllers grant)
    Set {
        module: "xinput1_4",
        switch: "INPUT",
        rollout: Rollout::Next, // VMMATE_INPUT=1, or VMMATE_FLIPS=next (input A/B pending)
    },
    Set {
        module: "xinput1_3",
        switch: "INPUT",
        rollout: Rollout::Next, // VMMATE_INPUT=1, or VMMATE_FLIPS=next (input A/B pending)
    },
    Set {
        module: "xinput9_1_0",
        switch: "INPUT",
        rollout: Rollout::Next, // VMMATE_INPUT=1, or VMMATE_FLIPS=next (input A/B pending)
    },
    Set {
        module: "xinput1_2",
        switch: "INPUT",
        rollout: Rollout::Next, // VMMATE_INPUT=1, or VMMATE_FLIPS=next (input A/B pending)
    },
    Set {
        module: "xinput1_1",
        switch: "INPUT",
        rollout: Rollout::Next, // VMMATE_INPUT=1, or VMMATE_FLIPS=next (input A/B pending)
    },
    // DirectSound playback in Rust (crates/vmmate-dsound), on by
    // default (opt-out VMMATE_AUDIO=0): the
    // module serves only with VMMATE_AUDIO=1 in its process (policy.rs sets it from this
    // switch) and declines to Wine's dsound_wine.dll otherwise; the same switch turns the
    // engine's Rust audio driver (vmmate-audio as winecoreaudio.so) on in every process
    Set {
        module: "dsound",
        switch: "AUDIO",
        rollout: Rollout::On,
    },
    // CNG in Rust (crates/vmmate-bcrypt on vmmate-crypto, docs/designs/crypto-bcrypt.md):
    // hashes, HMAC, PBKDF2, AES and the RNG; every other algorithm declines to Wine's bcrypt_wine.dll.
    // Flipped for AES and hashes (BC2): on by default, the module serves AES ECB/CBC/CFB8/GCM
    // and the MD5/SHA hashes with HMAC and PBKDF2 ([`crypto_scope`] "aes,hash": policy.rs passes
    // VMMATE_BCRYPT_SERVE); VMMATE_CRYPTO=1 or VMMATE_FLIPS=next adds RSA/ECDSA verify;
    // VMMATE_CRYPTO=0 or VMMATE_FLIPS=0 sends every export to Wine. Wine's bcrypt tests 23278
    // checks 0 failures with and without the set, Wycheproof clean
    Set {
        module: "bcrypt",
        switch: "CRYPTO",
        rollout: Rollout::Flip,
    },
    // The Windows Imaging Component's decode path in Rust (crates/vmmate-wic,
    // docs/designs/wic-rust.md): factory, PNG/JPEG/BMP decoders, format converter; every other
    // class and method is Wine's windowscodecs_wine.dll. Flipped on
    // (VMMATE_WIC=0 or VMMATE_FLIPS=0 off; with WIC=0 the guard-only level, [`FLAGS`] WIC_GUARD,
    // still screens headers before Wine's decoders). Its old blocker, the wic3 fuzz JPEG that
    // panics zune-jpeg 0.5.15 (idct/scalar.rs:36: Y 2x2, Cb 4x1), is refused before zune-jpeg runs
    // since b87667c52 (codec/jpeg.rs `sampling`, tests/fuzz_regress.rs), so the factory hands it to
    // Wine's decoder; every decode failure of ours goes to Wine's decoder or a WIC HRESULT, never a
    // panic (cargo fuzz -a passes, docs/designs/wic-rust.md).
    Set {
        module: "windowscodecs",
        switch: "WIC",
        rollout: Rollout::Flip,
    },
    // Windows Open and Save dialogs through the Mac panel (crates/vmmate-comdlg32, lane
    // file-dialogs, docs/designs/file-dialogs.md): GetOpenFileName/GetSaveFileName and the file
    // dialog classes ask the environment's broker (filedialogs.rs, started with the same switch);
    // hooks, templates, folder pickers and a missing broker go to Wine's comdlg32_wine.dll.
    // Opt-in (VMMATE_FILE_DIALOGS=1): no engine or app run yet, and the real panel needs a person
    Set {
        module: "comdlg32",
        switch: "FILE_DIALOGS",
        rollout: Rollout::Off,
    },
];

/// `system.reg` text with every class's InprocServer32 that names Wine's copy of `module`
/// (`<module>_wine.dll`, which Wine's DllRegisterServer writes when it runs inside that copy)
/// pointed back at `<module>.dll` in the same directory, the value Wine
/// alone writes (vmmate_modrt::comreg::front_value); None when no value names it. Only the
/// default value of `[Software\\Classes\\...CLSID\\{..}\\InprocServer32]` keys changes: with the
/// set installed it is our front, with the set taken out Wine's module again (its `_wine` copy
/// is gone, so the old value would leave the class without a server).
pub(crate) fn repair_class_servers(text: &str, module: &str) -> Option<String> {
    let needle = format!("{module}_wine.dll");
    if module.is_empty()
        || !text
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
    {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut server = false;
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        if line.starts_with('[') {
            let head = line.split(']').next().unwrap_or("").to_ascii_lowercase();
            server = head.starts_with("[software\\\\classes\\\\")
                && head.contains("clsid\\\\")
                && head.ends_with("\\\\inprocserver32");
        } else if server && line.starts_with("@=") {
            let body = line.trim_end_matches(['\n', '\r']);
            let nl = &line[body.len()..];
            let rest = &body[2..];
            let (kind, val) = rest
                .strip_prefix("str(2):")
                .map_or(("", rest), |v| ("str(2):", v));
            if let Some(front) = val
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .and_then(|v| vmmate_modrt::comreg::front_value(v, module))
            {
                out.push_str(&format!("@={kind}\"{front}\"{nl}"));
                changed = true;
                continue;
            }
        }
        out.push_str(line);
    }
    changed.then_some(out)
}

/// [`repair_class_servers`] on the stopped environment `dir`'s `system.reg`: whether it changed.
pub(crate) fn repair_env_class_servers(dir: &Path, module: &str) -> Result<bool> {
    let p = dir.join("system.reg");
    let Some(text) = crate::services::read_reg(&p)? else {
        return Ok(false);
    };
    match repair_class_servers(&text, module) {
        Some(new) => {
            crate::services::write_reg(&p, &new)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn var(name: &str) -> Option<String> {
    let v = raw_var(name);
    // VMMATE_VCRT=2 is on, plus the modules in KnownDLLs ([`sync_known_dlls`] reads the 2): the
    // sets and the engine processes see 1
    if name == "VCRT" && v.as_deref().map(str::trim) == Some("2") {
        return Some("1".into());
    }
    v
}

fn raw_var(name: &str) -> Option<String> {
    std::env::var(format!("VMMATE_{name}")).ok()
}

/// HKLM's KnownDLLs key as system.reg spells it.
const KNOWN_DLLS: &str = "System\\\\CurrentControlSet\\\\Control\\\\Session Manager\\\\KnownDLLs";

/// The KnownDLLs values vmmate wrote (module names), beside system.reg: a value is ours only when it
/// is listed here and still reads `"<module>"="<module>.dll"`, so a user's identical entry stays.
fn known_dlls_path(dir: &Path) -> PathBuf {
    dir.join(".vmmate-rustmods-known-dlls.json")
}

/// `system` (system.reg text) with `"<module>"="<module>.dll"` in HKLM KnownDLLs on or off, and
/// whether the value is ours afterwards. `owned`: we wrote it ([`known_dlls_path`]). A value we do
/// not own, or one somebody changed since, stays either way.
pub fn set_known_dll(system: &str, module: &str, on: bool, owned: bool) -> (String, bool) {
    let line = format!("\"{module}\"=\"{module}.dll\"");
    let mine = owned && crate::media::has_line(system, KNOWN_DLLS, &line);
    if on == mine || (!mine && crate::media::has_value(system, KNOWN_DLLS, module)) {
        return (system.to_string(), mine);
    }
    let new = crate::media::set_value(
        system,
        KNOWN_DLLS,
        module,
        on.then_some(line.as_str()),
        crate::media::unix_now(),
    );
    (new, on)
}

/// `VMMATE_VCRT=2` (docs/designs/crt-complete.md §7): each VCRT set installed in the
/// stopped environment `dir` is also listed in HKLM KnownDLLs, and taken out of it otherwise (our
/// exact values only). Wine 11's wineboot (`create_known_dlls`) maps the list as \KnownDlls sections
/// at every environment start, and ntdll's loader opens a KnownDLLs section before it searches the
/// app's directory, so an app-local Microsoft msvcr120.dll gives way to the front; the change applies
/// at the next start (the controller runs this on a stopped environment). Wine 9's wineboot creates
/// no sections. Whether system.reg changed. A running environment is left alone (its wineserver
/// would write system.reg over ours): the next cold start syncs.
///
/// Risk: a KnownDLLs entry sends every export the face does not serve to
/// Wine's copy, while the app-local partners (msvcp100-120, vcruntime140_1, msvcp140) stay
/// Microsoft's, so native and builtin CRT internals mix (C++ EH through __current_exception, FILE
/// and locale structs). vcruntime140 stays out of KnownDLLs until the =2 Mac panel (apps with an
/// app-local VC2010-2013 runtime, x64 FH4 apps) passes.
pub fn sync_known_dlls(
    dir: &Path,
    arch: &str,
    wine64: Option<&Path>,
    wine32: Option<&Path>,
) -> Result<bool> {
    if crate::env::prefix_is_running(dir) {
        return Ok(false);
    }
    let p = dir.join("system.reg");
    let Some(text) = crate::services::read_reg(&p)? else {
        return Ok(false);
    };
    let lp = known_dlls_path(dir);
    let owned: Vec<String> = crate::guestfs::read_capped(dir, &lp, 64 << 10)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let want = raw_var("VCRT").as_deref().map(str::trim) == Some("2");
    let subs = subs(arch, wine64, wine32);
    let mut new = text.clone();
    let mut now = Vec::new();
    for s in SETS.iter().filter(|s| s.switch == "VCRT") {
        let on = want && s.module != "vcruntime140" && set_present(dir, &subs, s.module);
        let ours = owned.iter().any(|m| m == s.module);
        let (t, mine) = set_known_dll(&new, s.module, on, ours);
        new = t;
        if mine {
            now.push(s.module.to_string());
        }
    }
    if new == text && now == owned {
        return Ok(false);
    }
    // listed before system.reg gains a value and unlisted after it loses one, so an interrupted
    // sync never leaves a value of ours unlisted
    let mut both = owned.clone();
    both.extend(now.iter().filter(|m| !owned.contains(m)).cloned());
    let list = |l: &[String]| -> Result<()> {
        if l.is_empty() {
            if lp.symlink_metadata().is_ok() {
                let root = crate::guestfs::open_dir(dir, dir)?;
                crate::guestfs::unlink_in(&root, ".vmmate-rustmods-known-dlls.json", &lp)?;
            }
            return Ok(());
        }
        crate::guestfs::write_atomic(dir, &lp, json!(l).to_string().as_bytes(), 0o644)
    };
    list(&both)?;
    if new != text {
        crate::services::write_reg(&p, &new)?;
    }
    list(&now)?;
    Ok(new != text)
}

impl Set {
    /// Whether the switch asks for the set (read when an environment is made or reset; a cold
    /// start keeps what the environment has).
    pub fn wanted(&self) -> bool {
        self.wanted_by(var(self.switch).as_deref()) || self.guard_wants(var("WIC_GUARD").as_deref())
    }

    /// Whether the windowscodecs guard-only level ([`FLAGS`] WIC_GUARD) asks for this set at the
    /// switch's value: it needs the set installed, whatever VMMATE_WIC says.
    fn guard_wants(&self, guard: Option<&str>) -> bool {
        self.module == "windowscodecs"
            && switch_value(guard, rollout_of("WIC_GUARD").is_some_and(|r| r.on()))
    }

    /// [`Set::guard_wants`] for the guard's and the flip arm's values.
    #[cfg(test)]
    fn guard_wants_with(&self, guard: Option<&str>, arm: Option<&str>) -> bool {
        self.module == "windowscodecs"
            && switch_value(
                guard,
                rollout_of("WIC_GUARD").is_some_and(|r| r.on_for(arm)),
            )
    }

    /// [`Set::wanted`] for the switch's value.
    fn wanted_by(&self, switch: Option<&str>) -> bool {
        switch_value(switch, self.rollout.on())
    }

    /// [`Set::wanted`] for the switch's and the flip arm's values.
    #[cfg(test)]
    fn wanted_with(&self, switch: Option<&str>, arm: Option<&str>) -> bool {
        switch_value(switch, self.rollout.on_for(arm))
    }

    /// Whether the set is on while its switch is unset (the flip arm applied).
    pub fn default_on(&self) -> bool {
        self.rollout.on()
    }
}

/// `1` on, `0` off (trimmed), anything else `default`.
fn switch_value(switch: Option<&str>, default: bool) -> bool {
    match switch.map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => default,
    }
}

/// Why `set` is off (an install's `reason`): its own switch, the flip arm, or not opted in.
fn off_reason(set: &Set) -> String {
    let sw = set.switch;
    if var(sw).as_deref().map(str::trim) == Some("0") {
        return format!("VMMATE_{sw}=0");
    }
    match set.rollout {
        Rollout::Flip => "VMMATE_FLIPS=0".to_string(),
        Rollout::Next => format!("VMMATE_{sw} not 1 (flip candidate: VMMATE_FLIPS=next)"),
        Rollout::On => format!("VMMATE_{sw}=0"),
        Rollout::Off => format!("VMMATE_{sw} not 1"),
    }
}

/// The rollout of a switch: its sets' (they share one), else its [`FLAGS`] entry; None for a
/// switch nobody knows.
fn rollout_of(switch: &str) -> Option<Rollout> {
    SETS.iter()
        .find(|s| s.switch == switch)
        .map(|s| s.rollout)
        .or_else(|| FLAGS.iter().find(|(f, _)| *f == switch).map(|(_, r)| *r))
}

/// Whether a switch (`AUDIO`, `INPUT`, `TEXT`, `GDI`) is on: `1` / `0`,
/// else its default (its sets' or its [`FLAGS`] entry's, under the flip arm). The controller
/// passes the [`PROCESS_SWITCHES`] into every engine process as `VMMATE_<switch>=1|0`
/// (policy.rs), where the Rust modules, the audio driver and the GDI engine read them.
pub fn switch_wanted(switch: &str) -> bool {
    let value = var(switch).or_else(|| {
        // the GDI engine's kill switch covers its DC tables too: VMMATE_GDI=0 alone turns both
        // off (VMMATE_GDI_DC=1 still asks for the tables on their own)
        (switch == "GDI_DC" && var("GDI").as_deref().map(str::trim) == Some("0"))
            .then(|| "0".into())
    });
    let default = rollout_of(switch).is_some_and(|r| r.on());
    switch_value(value.as_deref(), default)
}

/// [`switch_wanted`] for the switch's and the flip arm's values (without the GDI_DC rule).
#[cfg(test)]
fn switch_wanted_with(switch: &str, value: Option<&str>, arm: Option<&str>) -> bool {
    let default = rollout_of(switch).is_some_and(|r| r.on_for(arm));
    switch_value(value, default)
}

/// What the bcrypt set serves (BC2): None when CRYPTO is off; "aes,hash" on by default (the flipped
/// part: AES and the hashes with HMAC and PBKDF2; RSA/ECDSA stay Wine's); "all" with
/// `VMMATE_CRYPTO=1` or `VMMATE_FLIPS=next` (everything the module has, RSA/ECDSA verify too).
pub fn crypto_scope() -> Option<&'static str> {
    crypto_scope_in(var("CRYPTO").as_deref(), Arm::current())
}

fn crypto_scope_in(value: Option<&str>, arm: Arm) -> Option<&'static str> {
    match value.map(str::trim) {
        Some("0") => None,
        Some("1") => Some("all"),
        _ => match arm {
            Arm::Off => None,
            Arm::Default => Some("aes,hash"),
            Arm::Next => Some("all"),
        },
    }
}

/// The switches the controller passes into engine processes (policy.rs child_env).
pub const PROCESS_SWITCHES: &[&str] = &[
    "AUDIO",
    "INPUT",
    "GDI",
    "GDI_DC",
    "VCRT",
    "CRT2",
    "WIC",
    "WIC_GUARD",
];

/// The directory of built module sets (see the module comment), None when there is none.
pub fn find_sets_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VMMATE_MODULES") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    let real = std::fs::canonicalize(&exe).ok();
    [exe.parent(), real.as_deref().and_then(Path::parent)]
        .into_iter()
        .flatten()
        .flat_map(|d| [d.join("../Resources/windows/modules"), d.join("../modules")])
        .find(|d| d.is_dir())
        .and_then(|d| std::fs::canonicalize(d).ok())
}

/// Whether `user` (user.reg text) has an override for `module` other than ours. `ours` is
/// whether the environment has the set ([`set_present`]): without it, even our exact line is
/// somebody else's (winetricks' vcrun2015+ sets `"ucrtbase"="native,builtin"` for vcredist's
/// native ucrtbase.dll).
fn other_override(user: &str, module: &str, ours: bool) -> bool {
    let line = format!("\"{module}\"=\"native,builtin\"");
    crate::media::has_value(user, OVERRIDES, module)
        && !(ours && crate::media::has_line(user, OVERRIDES, &line))
}

/// `user` (user.reg text) with `<module>=native,builtin` on or off (a value somebody else set stays).
pub fn set_override(user: &str, module: &str, on: bool) -> String {
    let line = format!("\"{module}\"=\"native,builtin\"");
    let m = crate::media::has_line(user, OVERRIDES, &line);
    let other = !m && crate::media::has_value(user, OVERRIDES, module);
    let now = crate::media::unix_now();
    if on && !m && !other {
        crate::media::set_value(user, OVERRIDES, module, Some(&line), now)
    } else if !on && m {
        crate::media::set_value(user, OVERRIDES, module, None, now)
    } else {
        user.to_string()
    }
}

/// The set directory a build-module.py face's files are in.
fn face_sub(face: &str) -> Option<&'static str> {
    match face {
        "aarch64" | "arm64ec" => Some("system32"),
        "i386" => Some("syswow64"),
        _ => None,
    }
}

/// The files the manifest names for set directory `set_sub`, each checked against its
/// sha256: (file name, source path), Wine's copy and the implementations first, the front last
/// (an interrupted install leaves Wine's module in place, never a front without its DLLs).
/// Wine's copy is checked against the engine by the caller.
fn manifest_files(
    src: &Path,
    set_sub: &str,
    module: &str,
) -> std::result::Result<Vec<(String, PathBuf)>, String> {
    let mp = src.join("manifest.json");
    let text = std::fs::read_to_string(&mp).map_err(|e| format!("{}: {e}", mp.display()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", mp.display()))?;
    let faces = v["faces"]
        .as_object()
        .ok_or_else(|| format!("{}: no faces", mp.display()))?;
    let dir = src.join(set_sub);
    let check = |name: &str, want: Option<&str>| -> std::result::Result<PathBuf, String> {
        if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
            return Err(format!("{}: bad file name {name:?}", mp.display()));
        }
        let p = dir.join(name);
        let want = want.ok_or_else(|| format!("{}: no sha256 for {name}", mp.display()))?;
        let got = crate::util::sha256_file(&p).map_err(|e| e.to_string())?;
        if !got.eq_ignore_ascii_case(want) {
            return Err(format!(
                "{set_sub}/{name} does not match the manifest's sha256 (rebuild: scripts/build-module.py {module})"
            ));
        }
        Ok(p)
    };
    let mut impls = vec![];
    let mut front: Option<&str> = None;
    for (face, f) in faces {
        if face_sub(face).is_none() {
            return Err(format!("{}: unknown face {face}", mp.display()));
        }
        if face_sub(face) != Some(set_sub) {
            continue;
        }
        let name = f["impl"].as_str().unwrap_or("");
        if !name.starts_with(&format!("vmmate_{module}_")) || !name.ends_with(".dll") {
            return Err(format!("{}: bad impl {name:?} for {face}", mp.display()));
        }
        impls.push((name.to_string(), check(name, f["impl_sha256"].as_str())?));
        let fs = f["front_sha256"].as_str();
        if front.is_some_and(|x| Some(x) != fs) {
            return Err(format!(
                "{}: faces of {set_sub} disagree on the front",
                mp.display()
            ));
        }
        front = fs.or(Some(""));
    }
    let Some(front) = front else {
        return Ok(vec![]);
    };
    let wine_copy = format!("{module}_wine.dll");
    let mut out = vec![(wine_copy.clone(), dir.join(&wine_copy))];
    out.extend(impls);
    let fname = format!("{module}.dll");
    out.push((
        fname.clone(),
        check(&fname, Some(front).filter(|s| !s.is_empty()))?,
    ));
    Ok(out)
}

/// The vmmate files of `module` in an open environment directory (a listing of names only).
fn installed_impls(fd: &OwnedFd, shown: &Path, module: &str) -> Vec<String> {
    let prefix = format!("vmmate_{module}_");
    crate::guestfs::list_at(fd, shown)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|n| n.into_string().ok())
        .filter(|n| n.starts_with(&prefix) && n.ends_with(".dll"))
        .collect()
}

/// The environment's `drive_c/windows/<sub>` opened without following a link on the way (None
/// when it is not a directory there).
fn env_dir(dir: &Path, sub: &str) -> Option<(OwnedFd, PathBuf)> {
    let t = dir.join("drive_c/windows").join(sub);
    crate::guestfs::open_dir(dir, &t).ok().map(|fd| (fd, t))
}

fn same_bytes(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) if x.len() == y.len() => std::fs::read(a).ok() == std::fs::read(b).ok(),
        _ => false,
    }
}

/// A regular file in the environment (never through a link).
fn env_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file())
}

/// The environment's `<sub>/<module>_wine.dll`: the marker of an installed set (copied before
/// the front and the stamp, removed last by [`take_out`]).
fn marker_path(dir: &Path, sub: &str, m: &str) -> PathBuf {
    dir.join("drive_c/windows")
        .join(sub)
        .join(format!("{m}_wine.dll"))
}

/// Whether the set of `module` is installed in the environment `dir`: its `<module>_wine.dll`
/// marker in one of the directories (an install interrupted before the stamp has the marker: it
/// is copied first). Only then is a `<module>=native,builtin` override ours to remove.
/// The stamp alone does not count: it outlives nothing the
/// marker does not, and a stray one must not make a user's identical line ours.
fn set_present(dir: &Path, subs: &[(&str, &str, Option<&Path>)], m: &str) -> bool {
    subs.iter()
        .any(|(sub, _, _)| env_file(&marker_path(dir, sub, m)))
}

/// Whether `b` (a `<module>.dll` in the environment) may be replaced: Wine's module (the
/// engine's bytes, or any Wine builtin: "Wine builtin DLL" after the DOS header, as wineboot
/// checks before it updates a file, so an older engine's copy counts) or a front of ours (it
/// names its `vmmate_<module>_` implementations). Anything else is the user's (vcredist's native
/// ucrtbase.dll, also when an installer put it over our front): never overwritten.
fn replaceable(b: &[u8], m: &str, engine: Option<&[u8]>) -> bool {
    let ours = format!("vmmate_{m}_");
    b.get(0x40..0x50) == Some(b"Wine builtin DLL")
        || engine.is_some_and(|e| e == b)
        || b.windows(ours.len()).any(|w| w == ours.as_bytes())
}

/// The environment's `<sub>/<module>.dll`: None when it is missing or [`replaceable`], else why
/// the set must not go there (a link, or a native module somebody installed).
fn foreign_module(dir: &Path, sub: &str, m: &str, engine_dir: Option<&Path>) -> Option<String> {
    let p = dir
        .join("drive_c/windows")
        .join(sub)
        .join(format!("{m}.dll"));
    match std::fs::symlink_metadata(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        _ => {}
    }
    let b = match crate::guestfs::read_capped(dir, &p, 256 << 20) {
        Ok(b) => b,
        Err(e) => return Some(format!("{sub}/{m}.dll: {e}")),
    };
    let engine = engine_dir.and_then(|d| std::fs::read(d.join(format!("{m}.dll"))).ok());
    if replaceable(&b, m, engine.as_deref()) {
        return None;
    }
    Some(format!(
        "{sub}/{m}.dll is not Wine's module nor ours (a native one somebody installed: it stays, the set is not installed)"
    ))
}

/// The stamp of the engine modules a set was installed against (environment root, beside
/// user.reg): checked at each cold start ([`refresh`]).
fn stamp_path(dir: &Path, module: &str) -> PathBuf {
    dir.join(format!(".vmmate-rustmods-{module}.json"))
}

/// (environment directory, set subdirectory, engine module directory) per arch.
fn subs<'a>(
    arch: &str,
    wine64: Option<&'a Path>,
    wine32: Option<&'a Path>,
) -> Vec<(&'static str, &'static str, Option<&'a Path>)> {
    if arch == "win32" {
        vec![("system32", "syswow64", wine32)]
    } else {
        vec![
            ("system32", "system32", wine64),
            ("syswow64", "syswow64", wine32),
        ]
    }
}

/// The engine's modules as the stamp records them: per environment directory, size and mtime
/// (the cheap check) and, with `hash`, the sha256.
fn engine_stamp(subs: &[(&str, &str, Option<&Path>)], module: &str, hash: bool) -> Value {
    let mut v = serde_json::Map::new();
    for (sub, _, engine_dir) in subs {
        let p = engine_dir.map(|d| d.join(format!("{module}.dll")));
        let meta = p.as_deref().and_then(|p| std::fs::metadata(p).ok());
        let e = match (p, meta) {
            (Some(p), Some(m)) => {
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos() as u64);
                let mut e = json!({"len": m.len(), "mtime_ns": mtime});
                if hash {
                    e["sha256"] = json!(crate::util::sha256_file(&p).ok());
                }
                e
            }
            _ => Value::Null,
        };
        v.insert((*sub).to_string(), e);
    }
    Value::Object(v)
}

/// Install `set` into (or, switched off, remove it from) the stopped environment `dir`.
/// `sets_dir` holds the built sets; `wine64`/`wine32` are the engine's PE module directories
/// (aarch64-windows and i386-windows on a native arm64 engine). `copy` copies a host file to a
/// path in the environment.
pub fn install(
    dir: &Path,
    arch: &str,
    set: &Set,
    sets_dir: Option<&Path>,
    wine64: Option<&Path>,
    wine32: Option<&Path>,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    install_as(
        dir,
        arch,
        set,
        set.wanted(),
        sets_dir,
        wine64,
        wine32,
        &copy,
    )
}

/// A cold start of the stopped environment `dir`: when `set` is installed there and the
/// engine's module changed since (a reference-engine reinstall), the set is installed again
/// against the new engine, or taken out when it was built for another one (Wine's gdi32 must
/// match the engine's win32u). None when nothing changed (a stat per engine module).
pub fn refresh(
    dir: &Path,
    arch: &str,
    set: &Set,
    sets_dir: Option<&Path>,
    wine64: Option<&Path>,
    wine32: Option<&Path>,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Option<Value>> {
    let m = set.module;
    let subs = subs(arch, wine64, wine32);
    if !set_present(dir, &subs, m) {
        return Ok(None);
    }
    let sp = stamp_path(dir, m);
    let old: Option<Value> = crate::guestfs::read_capped(dir, &sp, 64 << 10)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let cheap = engine_stamp(&subs, m, false);
    // per directory: the engine has no module in either stamp (an engine without i386 gdi32,
    // a set without syswow64, where it previously reinstalled at every cold start), or both stamps
    // have it with the same known values
    let same = |old: &Value, new: &Value, keys: &[&str]| {
        subs.iter().all(|(sub, _, _)| {
            let (o, n) = (&old[*sub], &new[*sub]);
            (o.is_null() && n.is_null())
                || (!n.is_null() && keys.iter().all(|k| !n[*k].is_null() && o[*k] == n[*k]))
        })
    };
    if old
        .as_ref()
        .is_some_and(|o| o.get("complete") != Some(&Value::Bool(true)))
    {
        // an install that did not finish (or a stamp from before WX-1e): install again
        return install_as(dir, arch, set, true, sets_dir, wine64, wine32, &copy).map(Some);
    }
    if let Some(old) = &old {
        if same(old, &cheap, &["len", "mtime_ns"]) {
            return Ok(None);
        }
        let mut full = engine_stamp(&subs, m, true);
        full["complete"] = json!(true);
        if same(old, &full, &["sha256"]) {
            // touched, not changed: the cheap check holds again from the next start
            let _ = crate::guestfs::write_atomic(dir, &sp, full.to_string().as_bytes(), 0o644);
            return Ok(None);
        }
    }
    // changed (or installed before stamps): the environment keeps its switch, the engine check
    // decides
    install_as(dir, arch, set, true, sets_dir, wine64, wine32, &copy).map(Some)
}

#[allow(
    clippy::too_many_arguments,
    reason = "install's arguments and the switch"
)]
fn install_as(
    dir: &Path,
    arch: &str,
    set: &Set,
    wanted: bool,
    sets_dir: Option<&Path>,
    wine64: Option<&Path>,
    wine32: Option<&Path>,
    copy: &dyn Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    let m = set.module;
    let src = sets_dir
        .map(|d| d.join(m))
        .filter(|d| d.join("manifest.json").is_file());
    let subs = subs(arch, wine64, wine32);
    let wine_file = format!("{m}.dll");
    let wine_copy = format!("{m}_wine.dll");
    let reg = dir.join("user.reg");
    let user = crate::services::read_reg(&reg)?;
    let ours = set_present(dir, &subs, m);
    let mut reason: Option<String> = None;
    // the reason is only that this controller has no usable set (none found, or built for
    // another engine): an intact set already in the environment stays
    let mut no_source = false;
    if !wanted {
        reason = Some(off_reason(set));
    } else if src.is_none() {
        no_source = true;
        reason = Some(format!(
            "no module set {m} (scripts/build-module.py {m}; VMMATE_MODULES names the sets' directory)"
        ));
    } else if arch != "win64" && arch != "win32" {
        reason = Some(format!("arch {arch}"));
    } else if user.as_deref().is_some_and(|u| other_override(u, m, ours)) {
        reason = Some(format!(
            "HKCU\\Software\\Wine\\DllOverrides {m} has another value (it decides which {m} loads)"
        ));
    }
    // every subdirectory the set has must match the engine's module (see the module comment),
    // and every file its manifest's hash
    let mut plan = vec![];
    if reason.is_none() {
        let src = src.as_deref().unwrap_or(Path::new(""));
        for (sub, set_sub, engine_dir) in &subs {
            let from = src.join(set_sub);
            if !from.is_dir() {
                continue;
            }
            let engine_mod = engine_dir.map(|d| d.join(&wine_file));
            if !engine_mod
                .as_deref()
                .is_some_and(|e| same_bytes(e, &from.join(&wine_copy)))
            {
                no_source = true;
                reason = Some(format!(
                    "module set {m} ({sub}) was built for another engine: its {wine_copy} is not this engine's {wine_file} (rebuild: scripts/build-module.py {m} --engine <Wine.app>)"
                ));
                break;
            }
            match manifest_files(src, set_sub, m) {
                Ok(files) if files.is_empty() => {}
                Ok(files) => plan.push((*sub, files)),
                Err(e) => {
                    reason = Some(format!("module set {m}: {e}"));
                    break;
                }
            }
        }
        if reason.is_none() && plan.is_empty() {
            reason = Some(format!("module set {m} has no files for {arch}"));
        }
        // a native module the user installed: refused, the environment left as it is
        if reason.is_none() {
            for (sub, _) in &plan {
                let engine_dir = subs.iter().find(|s| s.0 == *sub).and_then(|s| s.2);
                if let Some(why) = foreign_module(dir, sub, m, engine_dir) {
                    let why = format!("module set {m}: {why}");
                    eprintln!("vmmate: {}: {why}", dir.display());
                    if ours {
                        // an installer's module over our front: the refusal is recorded against
                        // this engine, so `refresh` does not redo it (hash, refuse) at every cold
                        // start; the next engine change checks again
                        let mut stamp = engine_stamp(&subs, m, true);
                        stamp["complete"] = json!(true);
                        stamp["refused"] = json!(why);
                        crate::guestfs::write_atomic(
                            dir,
                            &stamp_path(dir, m),
                            stamp.to_string().as_bytes(),
                            0o644,
                        )?;
                    }
                    return Ok(
                        json!({"enabled": false, "copied": [], "registry_changed": [], "reason": why}),
                    );
                }
            }
        }
    }
    // An environment cloned from a base that has the set, created by a controller whose dev
    // `target/modules` was rebuilt for another (staged) engine, used to get Wine's module back:
    // a 32-bit Delphi app's wine-share run of 2026-11-03 ran Wine's i386 gdi32 that way.
    // Kept only when the installed set is complete and its `<module>_wine.dll` in every
    // directory is still this engine's module (Wine's gdi32 must match the engine's win32u).
    // (an override somebody else set and an unsupported arch are refused before the source
    // check only when a source exists: check them here too)
    let kept = no_source
        && ours
        && (arch == "win64" || arch == "win32")
        && !user.as_deref().is_some_and(|u| other_override(u, m, ours))
        && installed_intact(dir, &subs, m);
    if kept {
        let why = reason.take().unwrap_or_default();
        eprintln!(
            "vmmate: {}: module set {m}: kept the installed set ({why})",
            dir.display()
        );
        reason = None;
        plan.clear();
    }
    let on = reason.is_none();
    let mut copied = vec![];
    let sp = stamp_path(dir, m);
    let root = crate::guestfs::open_dir(dir, dir)?;
    let sp_name = format!(".vmmate-rustmods-{m}.json");
    if on && !kept {
        let mut dirs = vec![];
        for (sub, files) in &plan {
            let Some((fd, t)) = env_dir(dir, sub) else {
                return Err(Error::io_path(
                    "install module set into",
                    &dir.join("drive_c/windows").join(sub),
                    std::io::Error::from(std::io::ErrorKind::NotFound),
                ));
            };
            dirs.push((*sub, fd, t, files));
        }
        // all or nothing: no stamp while files are copied (a cold start after an interrupted
        // install installs again: `refresh`); every directory's implementations and Wine's
        // copy first, then the fronts; a failed copy takes the set out again
        crate::guestfs::unlink_in(&root, &sp_name, &sp)?;
        let fronts = dirs
            .iter()
            .flat_map(|(sub, _, t, files)| files.last().map(|f| (*sub, t, f)));
        let rest = dirs.iter().flat_map(|(sub, _, t, files)| {
            files[..files.len().saturating_sub(1)]
                .iter()
                .map(move |f| (*sub, t, f))
        });
        let mut failed = None;
        for (sub, t, (name, f)) in rest.chain(fronts) {
            let dst = t.join(name);
            if let Err(e) = copy(f, &dst) {
                failed = Some(Error::io_path("copy module set file to", &dst, e));
                break;
            }
            copied.push(format!("{sub}/{name}"));
        }
        if let Some(e) = failed {
            let undone = take_out(dir, &subs, m, copy);
            return Err(match undone {
                Ok(_) => e,
                Err(u) => Error::io_path(
                    "take out the partly installed module set (the next start retries)",
                    dir,
                    std::io::Error::other(format!("{e}; {u}")),
                ),
            });
        }
        // implementations of an earlier set that this one no longer has: only now that the
        // new front (which no longer loads them) is in place
        for (_, fd, t, files) in &dirs {
            for name in installed_impls(fd, t, m) {
                if !files.iter().any(|(n, _)| *n == name) {
                    let _ = crate::guestfs::unlink_in(fd, &name, &t.join(&name));
                }
            }
        }
        let mut stamp = engine_stamp(&subs, m, true);
        stamp["complete"] = json!(true);
        // what was installed, per directory (file name -> sha256): [`installed_intact`]
        // checks a kept set against it
        let mut files = serde_json::Map::new();
        for (sub, list) in &plan {
            let mut f = serde_json::Map::new();
            for (name, from) in list {
                f.insert(name.clone(), json!(crate::util::sha256_file(from).ok()));
            }
            files.insert((*sub).to_string(), Value::Object(f));
        }
        stamp["files"] = Value::Object(files);
        stamp["version"] = json!(STAMP_VERSION);
        crate::guestfs::write_atomic(dir, &sp, stamp.to_string().as_bytes(), 0o644)?;
    }
    // the override: set after the files (on), removed before them (off: an interrupted take-out
    // leaves the front without the override, Wine's builtin loads, and the marker makes the next
    // reset finish it); removed only when the set is ours (an identical line without the set is
    // somebody else's)
    // switched off over an installer's native module (winetricks vcrun2022 put its ucrtbase.dll
    // over our front, with the same native,builtin line): take_out keeps that module, so the
    // line that loads it stays too, now the user's; every directory
    // counts, with or without its marker: take_out removes each directory's marker as it goes,
    // so after a take-out interrupted past system32 the kept module there has none
    let keeps_native = !on
        && ours
        && subs
            .iter()
            .any(|(sub, _, engine_dir)| foreign_module(dir, sub, m, *engine_dir).is_some());
    let mut changed = vec![];
    if let Some(text) = user.filter(|_| on || (ours && !keeps_native)) {
        let new = set_override(&text, m, on);
        if new != text {
            crate::services::write_reg(&reg, &new)?;
            changed.push("user.reg");
        }
    }
    if !on {
        copied = take_out(dir, &subs, m, copy)?;
        crate::guestfs::unlink_in(&root, &sp_name, &sp)?;
    }
    // classes a registration through the front pointed at Wine's copy (before the front's
    // DllRegisterServer fixed them up): back on <m>.dll, the front when on,
    // Wine's module when off
    if repair_env_class_servers(dir, m)? {
        changed.push("system.reg");
    }
    let mut out =
        json!({"enabled": on,"copied": copied, "registry_changed": changed, "reason": reason});
    if kept {
        out["kept"] = json!(true);
    }
    Ok(out)
}

/// The install stamp's format: 2 lists every installed file per directory.
const STAMP_VERSION: u64 = 2;
/// Most files a stamp may list for one directory.
const MAX_STAMP_FILES: usize = 16;
/// Largest front read to find the implementations it forwards to.
const MAX_FRONT: u64 = 16 << 20;

/// Whether the set installed in `dir` is whole and matches this engine: a complete stamp, and
/// in every directory the set went into, the marker is the engine's module byte for byte, the
/// front is ours ([`replaceable`]) and the implementations are there. Which directories and
/// files: the stamp's `files` (name -> sha256, each verified); a stamp from before it
/// needs a marker in every directory whose engine has the module (a take-out
/// interrupted after system32 leaves syswow64 alone with a complete stamp: not kept) and each
/// implementation the front forwards to.
fn installed_intact(dir: &Path, subs: &[(&str, &str, Option<&Path>)], m: &str) -> bool {
    let Some(stamp) = crate::guestfs::read_capped(dir, &stamp_path(dir, m), 64 << 10)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(|v| v.get("complete") == Some(&Value::Bool(true)) && v.get("refused").is_none())
    else {
        return false;
    };
    // a stamp of this version lists the files; one without `version` (lanes before
    // wow-text2) falls back to markers and the front's forwarders. That fallback can go once
    // every environment has been through one engine change (each reinstall writes a new stamp).
    let files = stamp.get("files").and_then(Value::as_object);
    if stamp.get("version").and_then(Value::as_u64) >= Some(STAMP_VERSION) && files.is_none() {
        return false;
    }
    if files.is_some_and(|f| f.len() > subs.len()) {
        return false;
    }
    let mut any = false;
    for (sub, _, engine_dir) in subs {
        let marker = marker_path(dir, sub, m);
        let engine_mod = engine_dir
            .map(|d| d.join(format!("{m}.dll")))
            .filter(|p| p.is_file());
        let listed = match files {
            Some(f) => match f.get(*sub) {
                Some(Value::Object(l)) => Some(l),
                Some(_) => return false,
                // not installed there: no piece of it may be either
                None if env_file(&marker) => return false,
                None => continue,
            },
            None if env_file(&marker) => None,
            None if engine_mod.is_some() => return false,
            None => continue,
        };
        let Some(engine_mod) = engine_mod else {
            return false;
        };
        // the marker through guestfs (no link in the environment's path is followed)
        let same = std::fs::metadata(&engine_mod).is_ok_and(|e| {
            crate::guestfs::read_capped(dir, &marker, e.len().saturating_add(1))
                .ok()
                .zip(std::fs::read(&engine_mod).ok())
                .is_some_and(|(a, b)| a == b)
        });
        if !same {
            return false;
        }
        let front_path = marker.with_file_name(format!("{m}.dll"));
        // a front is a forwarder DLL of a few KB
        let Some(front) = env_file(&front_path)
            .then(|| crate::guestfs::read_capped(dir, &front_path, MAX_FRONT).ok())
            .flatten()
        else {
            return false;
        };
        let ours = format!("vmmate_{m}_");
        if !front.windows(ours.len()).any(|w| w == ours.as_bytes()) {
            return false;
        }
        let at = |name: &str| marker.with_file_name(name);
        let whole = match listed {
            Some(l) => {
                // bounded (a set has Wine's copy, a front and a few implementations), every
                // implementation the front forwards to listed, each file hashed as it streams
                l.len() <= MAX_STAMP_FILES
                    && l.contains_key(&format!("{m}.dll"))
                    && forwarded_impls(&front, m).iter().all(|n| l.contains_key(n))
                    && l.iter().all(|(name, sha)| {
                        !name.contains(['/', '\\'])
                            && !name.starts_with('.')
                            && sha.as_str().is_some_and(|want| {
                                env_file(&at(name))
                                    && crate::util::sha256_guest_file_in(dir, &at(name))
                                        .is_ok_and(|got| got.eq_ignore_ascii_case(want))
                            })
                    })
            }
            None => {
                let impls = forwarded_impls(&front, m);
                !impls.is_empty() && impls.iter().all(|n| env_file(&at(n)))
            }
        };
        if !whole {
            return false;
        }
        any = true;
    }
    any
}

/// The implementation DLLs a front forwards to: each `vmmate_<module>_<tag>.` in its bytes
/// (forwarder strings `vmmate_gdi32_x86.ScriptItemize`) as `vmmate_<module>_<tag>.dll`.
fn forwarded_impls(front: &[u8], m: &str) -> std::collections::BTreeSet<String> {
    let pre = format!("vmmate_{m}_");
    let p = pre.as_bytes();
    let mut out = std::collections::BTreeSet::new();
    let mut i = 0;
    while i + p.len() <= front.len() {
        if &front[i..i + p.len()] != p {
            i += 1;
            continue;
        }
        let tag_at = i + p.len();
        let tag_len = front[tag_at..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
            .count();
        if tag_len > 0 && front.get(tag_at + tag_len) == Some(&b'.') {
            let tag = String::from_utf8_lossy(&front[tag_at..tag_at + tag_len]);
            out.insert(format!("{pre}{tag}.dll"));
        }
        i = tag_at + tag_len;
    }
    out
}

/// Wine's module back in every directory where the set is installed (its `<module>_wine.dll`
/// marker), from the engine only (never the environment's own copy: a guest may have replaced
/// it); then the implementations and the marker go.
fn take_out(
    dir: &Path,
    subs: &[(&'static str, &'static str, Option<&Path>)],
    m: &str,
    copy: &dyn Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Vec<String>> {
    let wine_file = format!("{m}.dll");
    let wine_copy = format!("{m}_wine.dll");
    let mut done = vec![];
    for (sub, _, engine_dir) in subs {
        let Some((fd, t)) = env_dir(dir, sub) else {
            continue;
        };
        let marker = t.join(&wine_copy);
        if !env_file(&marker) {
            continue;
        }
        let Some(restore) = engine_dir
            .map(|d| d.join(&wine_file))
            .filter(|p| p.is_file())
        else {
            done.push(format!(
                "{sub}: not restored (the engine has no {wine_file})"
            ));
            continue;
        };
        let dst = t.join(&wine_file);
        // a native module an installer put over our front stays; it needs none of
        // the set's files
        if let Some(why) = foreign_module(dir, sub, m, *engine_dir) {
            done.push(format!("{sub}: kept ({why})"));
        } else {
            copy(&restore, &dst).map_err(|e| Error::io_path("restore Wine module to", &dst, e))?;
            done.push(format!("{sub}: restored"));
        }
        for name in installed_impls(&fd, &t, m) {
            let _ = crate::guestfs::unlink_in(&fd, &name, &t.join(&name));
        }
        let _ = crate::guestfs::unlink_in(&fd, &wine_copy, &marker);
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const USER: &str = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1791879820\n#time=1dd5aec2721b144\n\"mscoree\"=\"\"\n\n[Software\\\\Wine\\\\Fonts] 1\n";

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-rustmods-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // guestfs wants the real path (/var is a link to /private/var)
        std::fs::canonicalize(&d).unwrap()
    }

    fn put(p: &Path, b: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b).unwrap();
    }

    fn env(root: &Path) -> PathBuf {
        let e = root.join("env");
        put(&e.join("drive_c/windows/system32/gdi32.dll"), b"wine64");
        put(&e.join("drive_c/windows/syswow64/gdi32.dll"), b"wine32");
        put(&e.join("user.reg"), USER.as_bytes());
        e
    }

    fn h(b: &[u8]) -> String {
        crate::util::sha256_hex(b)
    }

    /// A built set: `wine64` is its copy of the engine's 64-bit gdi32.
    fn sets(root: &Path, wine64: &[u8]) -> PathBuf {
        let s = root.join("modules");
        let g = s.join("gdi32");
        put(&g.join("system32/gdi32.dll"), b"front64 vmmate_gdi32_");
        put(&g.join("system32/vmmate_gdi32_arm64.dll"), b"a64");
        put(&g.join("system32/vmmate_gdi32_arm64ec.dll"), b"ec");
        put(&g.join("system32/gdi32_wine.dll"), wine64);
        put(&g.join("syswow64/gdi32.dll"), b"front32 vmmate_gdi32_");
        put(&g.join("syswow64/vmmate_gdi32_x86.dll"), b"x86");
        put(&g.join("syswow64/gdi32_wine.dll"), b"wine32");
        // not in the manifest: never copied
        put(&g.join("system32/stray.dll"), b"stray");
        let manifest = json!({"module": "gdi32", "faces": {
            "aarch64": {"impl": "vmmate_gdi32_arm64.dll", "impl_sha256": h(b"a64"), "front_sha256": h(b"front64 vmmate_gdi32_")},
            "arm64ec": {"impl": "vmmate_gdi32_arm64ec.dll", "impl_sha256": h(b"ec"), "front_sha256": h(b"front64 vmmate_gdi32_")},
            "i386": {"impl": "vmmate_gdi32_x86.dll", "impl_sha256": h(b"x86"), "front_sha256": h(b"front32 vmmate_gdi32_")},
        }});
        put(&g.join("manifest.json"), manifest.to_string().as_bytes());
        s
    }

    fn engine(root: &Path, wine64: &[u8]) -> (PathBuf, PathBuf) {
        let w64 = root.join("engine/aarch64-windows");
        let w32 = root.join("engine/i386-windows");
        put(&w64.join("gdi32.dll"), wine64);
        put(&w32.join("gdi32.dll"), b"wine32");
        (w64, w32)
    }

    fn copy(f: &Path, t: &Path) -> std::io::Result<u64> {
        std::fs::copy(f, t)
    }

    const SET: Set = Set {
        module: "gdi32",
        switch: "TEXT_TEST_UNSET_SWITCH",
        rollout: Rollout::On,
    };
    const OFF: Set = Set {
        rollout: Rollout::Off,
        ..SET
    };

    /// VMMATE_VCRT=2's KnownDLLs values are ours alone; another value stays.
    #[test]
    fn known_dlls_take_only_our_values() {
        const SYS: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n[System\\\\CurrentControlSet\\\\Control\\\\Session Manager\\\\KnownDLLs] 1700000000\n#time=1d9\n\"kernel32\"=\"kernel32.dll\"\n";
        let (on, mine) = set_known_dll(SYS, "msvcr120", true, false);
        assert!(mine && on.contains("\"msvcr120\"=\"msvcr120.dll\""), "{on}");
        assert!(on.contains("\"kernel32\"=\"kernel32.dll\""));
        assert_eq!(
            set_known_dll(&on, "msvcr120", true, true),
            (on.clone(), true),
            "idempotent"
        );
        assert_eq!(
            set_known_dll(&on, "msvcr120", false, true),
            (SYS.to_string(), false),
            "off restores"
        );
        assert_eq!(
            set_known_dll(SYS, "msvcr120", false, false),
            (SYS.to_string(), false)
        );
        // somebody else's value for the name stays, on or off
        let theirs = SYS.replace("\"kernel32\"", "\"msvcr120\"=\"other.dll\"\n\"kernel32\"");
        assert_eq!(
            set_known_dll(&theirs, "msvcr120", true, false),
            (theirs.clone(), false)
        );
        assert_eq!(
            set_known_dll(&theirs, "msvcr120", false, true),
            (theirs.clone(), false)
        );
        // the user's own identical value (we never wrote it) stays when =2 goes off
        assert_eq!(
            set_known_dll(&on, "msvcr120", false, false),
            (on.clone(), false)
        );
        assert_eq!(
            set_known_dll(&on, "msvcr120", true, false),
            (on.clone(), false)
        );
        // a system.reg without the key gets it
        let bare = "WINE REGISTRY Version 2\n";
        let (added, _) = set_known_dll(bare, "msvcr100", true, false);
        assert!(
            added.contains("Session Manager\\\\KnownDLLs]")
                && added.contains("\"msvcr100\"=\"msvcr100.dll\""),
            "{added}"
        );
        // the VCRT sets are flipped on (all-on build), =0 the kill switch, and =2 is on for the
        // sets (var maps it to 1)
        for s in SETS.iter().filter(|s| s.switch == "VCRT") {
            assert_eq!(s.rollout, Rollout::Flip, "{}", s.module);
            assert!(s.wanted_by(Some("1")) && !s.wanted_by(Some("0")));
        }
    }

    /// Train 73: the guard-only level is default on (unset or `1` on, `0` off, the flip arm's
    /// `VMMATE_FLIPS=0` off), and it installs only the windowscodecs set.
    #[test]
    fn wic_guard_default_on_installs_only_the_windowscodecs_set() {
        assert!(SETS.iter().any(|s| s.module == "windowscodecs"));
        assert_eq!(rollout_of("WIC_GUARD"), Some(Rollout::Flip));
        for s in SETS {
            let wic = s.module == "windowscodecs";
            for arm in [None, Some("1"), Some("next")] {
                assert_eq!(
                    s.guard_wants_with(None, arm),
                    wic,
                    "{} unset {arm:?}",
                    s.module
                );
                assert_eq!(
                    s.guard_wants_with(Some("1"), arm),
                    wic,
                    "{} 1 {arm:?}",
                    s.module
                );
                assert!(
                    !s.guard_wants_with(Some("0"), arm),
                    "{} 0 {arm:?}",
                    s.module
                );
            }
            assert!(
                !s.guard_wants_with(None, Some("0")),
                "{} VMMATE_FLIPS=0",
                s.module
            );
            assert_eq!(
                s.guard_wants_with(Some("1"), Some("0")),
                wic,
                "{}",
                s.module
            );
            if var("WIC_GUARD").is_none() && var("FLIPS").is_none() {
                assert_eq!(s.guard_wants(None), wic, "{}", s.module);
            }
        }
        assert!(switch_wanted_with("WIC_GUARD", None, None));
        assert!(switch_wanted_with("WIC_GUARD", Some("1"), None));
        assert!(!switch_wanted_with("WIC_GUARD", Some("0"), None));
    }

    /// vmmate-wic serves a process only when VMMATE_WIC=1 or VMMATE_WIC_GUARD=1
    /// reaches it, so both go to every engine process as 1|0; a later rollout flip of either then
    /// reaches the processes instead of leaving them on Wine.
    #[test]
    fn both_wic_switches_reach_every_process() {
        for sw in ["WIC", "WIC_GUARD"] {
            assert!(PROCESS_SWITCHES.contains(&sw), "{sw}");
        }
    }

    #[test]
    fn audio_default_on_input_default_off() {
        // a switch no set has is off; AUDIO is on by default (flips-1101), INPUT a flip
        // candidate (its A/B has not run), the GDI flags flipped on,
        // unless the runner's environment sets them
        assert!(!switch_wanted("NO_SUCH_SWITCH_FOR_TESTS"));
        for sw in PROCESS_SWITCHES {
            let want = match *sw {
                "AUDIO" => Rollout::On,
                "INPUT" => Rollout::Next,
                _ => Rollout::Flip,
            };
            assert_eq!(rollout_of(sw), Some(want), "{sw}");
            let sets: Vec<_> = SETS.iter().filter(|s| s.switch == *sw).collect();
            assert!(sets.iter().all(|s| s.rollout == want), "{sw}");
            assert_eq!(sets.is_empty(), FLAGS.iter().any(|(f, _)| f == sw), "{sw}");
            for arm in [None, Some("0"), Some("next")] {
                assert_eq!(
                    switch_wanted_with(sw, None, arm),
                    want.on_for(arm),
                    "{sw} {arm:?}"
                );
            }
            if var(sw).is_none() && var("FLIPS").is_none() && var("GDI").is_none() {
                assert_eq!(switch_wanted(sw), want.on_for(None), "{sw}");
            }
        }
    }

    /// Lane flips: the shared arm moves only Flip and Next components, and a component's own
    /// switch always wins over it (each flip keeps its kill switch).
    #[test]
    fn flip_arm_matrix() {
        use Rollout::*;
        // (rollout, arm) -> default
        let cases = [
            (On, None, true),
            (On, Some("0"), true),
            (On, Some("next"), true),
            (Off, None, false),
            (Off, Some("0"), false),
            (Off, Some("next"), false),
            (Flip, None, true),
            (Flip, Some("1"), true),
            (Flip, Some("bogus"), false),
            (Flip, Some(""), true),
            (Flip, Some(" 0\n"), false),
            (Flip, Some("0"), false),
            (Flip, Some("next"), true),
            (Next, None, false),
            (Next, Some("1"), false),
            (Next, Some("0"), false),
            (Next, Some(" next "), true),
            (Next, Some("NEXT"), false),
            (On, Some("bogus"), true),
        ];
        for (r, arm, on) in cases {
            assert_eq!(r.on_for(arm), on, "{r:?} {arm:?}");
            let set = Set { rollout: r, ..SET };
            assert_eq!(set.wanted_with(None, arm), on, "{r:?} {arm:?}");
            assert!(set.wanted_with(Some("1"), arm), "{r:?} {arm:?}: =1 wins");
            assert!(!set.wanted_with(Some("0"), arm), "{r:?} {arm:?}: =0 wins");
            assert_eq!(set.wanted_with(Some("yes"), arm), on, "{r:?} {arm:?}");
        }
        // the flipped and candidate components of this lane, by name
        assert_eq!(rollout_of("GDI"), Some(Flip));
        assert_eq!(rollout_of("GDI_DC"), Some(Flip));
        assert_eq!(rollout_of("CRYPTO"), Some(Flip));
        assert_eq!(rollout_of("INPUT"), Some(Next));
        assert_eq!(rollout_of("WIC"), Some(Flip));
        assert_eq!(rollout_of("TEXT"), Some(On));
        assert!(
            !switch_wanted_with("GDI", Some("0"), None),
            "own switch wins"
        );
        assert!(switch_wanted_with("CRYPTO", Some("1"), Some("0")));
        // BC2: bcrypt on by default for AES and hashes; =1 or the next arm serves everything, =0 or the
        // off arm nothing; the scope follows exactly when the set is wanted
        assert!(switch_wanted_with("CRYPTO", None, None));
        assert!(!switch_wanted_with("CRYPTO", Some("0"), None));
        assert!(!switch_wanted_with("CRYPTO", None, Some("0")));
        for (value, arm, want) in [
            (None, Arm::Default, Some("aes,hash")),
            (Some(""), Arm::Default, Some("aes,hash")),
            (Some("yes"), Arm::Default, Some("aes,hash")),
            (None, Arm::Next, Some("all")),
            (None, Arm::Off, None),
            (Some("1"), Arm::Default, Some("all")),
            (Some(" 1 "), Arm::Off, Some("all")),
            (Some("0"), Arm::Default, None),
            (Some("0"), Arm::Next, None),
        ] {
            assert_eq!(crypto_scope_in(value, arm), want, "{value:?} {arm:?}");
            let on = rollout_of("CRYPTO").is_some_and(|r| r.on_in(arm));
            assert_eq!(want.is_some(), switch_value(value, on), "{value:?} {arm:?}");
        }
        // allon-wic: the whole windowscodecs module on unless VMMATE_WIC=0 or VMMATE_FLIPS=0
        assert!(switch_wanted_with("WIC", None, None));
        assert!(switch_wanted_with("WIC", None, Some("next")));
        assert!(!switch_wanted_with("WIC", Some("0"), None));
        assert!(!switch_wanted_with("WIC", None, Some("0")));
    }

    #[test]
    fn installs_restores_and_checks_the_engine() {
        let root = tmp("a");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        let order = RefCell::new(vec![]);
        let rec = |f: &Path, t: &Path| {
            order
                .borrow_mut()
                .push(t.strip_prefix(&e).unwrap().display().to_string());
            std::fs::copy(f, t)
        };
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), rec).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        let s32 = e.join("drive_c/windows/system32");
        assert_eq!(
            std::fs::read(s32.join("gdi32.dll")).unwrap(),
            b"front64 vmmate_gdi32_"
        );
        assert!(s32.join("vmmate_gdi32_arm64.dll").is_file());
        assert!(s32.join("vmmate_gdi32_arm64ec.dll").is_file());
        assert!(!s32.join("stray.dll").exists(), "only the manifest's files");
        assert_eq!(
            std::fs::read(e.join("drive_c/windows/syswow64/gdi32.dll")).unwrap(),
            b"front32 vmmate_gdi32_"
        );
        // the front last in each directory
        let order = order.into_inner();
        for sub in ["system32", "syswow64"] {
            let mine: Vec<_> = order.iter().filter(|p| p.contains(sub)).collect();
            assert!(mine.last().unwrap().ends_with("/gdi32.dll"), "{order:?}");
            assert_eq!(mine.len(), if sub == "system32" { 4 } else { 3 });
        }
        assert!(stamp_path(&e, "gdi32").is_file());
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(user.contains("\"gdi32\"=\"native,builtin\""));
        // switched off: Wine's back, ours gone, override removed
        let r = install(&e, "win64", &OFF, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false);
        assert_eq!(std::fs::read(s32.join("gdi32.dll")).unwrap(), b"wine64");
        assert!(!s32.join("vmmate_gdi32_arm64.dll").exists());
        assert!(!s32.join("gdi32_wine.dll").exists());
        assert!(!stamp_path(&e, "gdi32").exists());
        assert_eq!(
            std::fs::read(e.join("drive_c/windows/syswow64/gdi32.dll")).unwrap(),
            b"wine32"
        );
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(!user.contains("\"gdi32\""));
        assert!(user.contains("\"mscoree\"=\"\""));
        // a set built for another engine is not installed
        let s2 = sets(&root.join("other"), b"older-wine64");
        let r = install(&e, "win64", &SET, Some(&s2), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false);
        assert!(r["reason"].as_str().unwrap().contains("another engine"));
        assert_eq!(std::fs::read(s32.join("gdi32.dll")).unwrap(), b"wine64");
        // no sets at all
        let r = install(&e, "win64", &SET, None, Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_intact_set_stays_when_this_controller_has_none_for_the_engine() {
        // wow-text: a clone of a base with the set, made by a controller whose dev sets were
        // rebuilt for another engine (or that has none), keeps the set
        let root = tmp("keep-intact");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        let s32 = e.join("drive_c/windows/system32");
        let other = sets(&root.join("other"), b"staged-wine64");
        for sd in [Some(other.as_path()), None] {
            let r = install(&e, "win64", &SET, sd, Some(&w64), Some(&w32), copy).unwrap();
            assert_eq!(r["enabled"], true, "{r}");
            assert_eq!(r["kept"], true, "{r}");
            assert_eq!(
                std::fs::read(s32.join("gdi32.dll")).unwrap(),
                b"front64 vmmate_gdi32_"
            );
            assert!(s32.join("vmmate_gdi32_arm64.dll").is_file());
        }
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(user.contains("\"gdi32\"=\"native,builtin\""));
        // the engine changed under the kept set: no longer intact, taken out
        put(&w64.join("gdi32.dll"), b"wine64-newer");
        let r = install(
            &e,
            "win64",
            &SET,
            Some(&other),
            Some(&w64),
            Some(&w32),
            copy,
        )
        .unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert_eq!(
            std::fs::read(s32.join("gdi32.dll")).unwrap(),
            b"wine64-newer"
        );
        // an incomplete install is not kept either (back on the first engine: the environment's
        // restored copy of the newer one would read as somebody's native module)
        put(&w64.join("gdi32.dll"), b"wine64");
        put(&s32.join("gdi32.dll"), b"wine64");
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        put(&stamp_path(&e, "gdi32"), b"{}");
        let r = install(&e, "win64", &SET, None, Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        // switched off still takes it out
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        let r = install(&e, "win64", &OFF, None, Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert_eq!(std::fs::read(s32.join("gdi32.dll")).unwrap(), b"wine64");
        // somebody else's override of the module: not kept, and their line stays
        let theirs =
            crate::media::set_value(USER, OVERRIDES, "gdi32", Some("\"gdi32\"=\"builtin\""), 1);
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        put(&e.join("user.reg"), theirs.as_bytes());
        let r = install(&e, "win64", &SET, None, Some(&w64), Some(&w32), copy).unwrap();
        assert_ne!(r["kept"], true, "{r}");
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(user.contains("\"gdi32\"=\"builtin\""), "theirs stays");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A half set (a take-out interrupted after system32, stamp
    /// still complete) and a set with a missing or changed implementation are not kept; a stamp
    /// from before `files` falls back to markers everywhere the engine has the module and the
    /// implementations the front forwards to.
    #[test]
    fn a_half_or_damaged_set_is_not_kept() {
        let root = tmp("keep-half");
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        let fresh = |name: &str| {
            let e = root.join(name);
            put(&e.join("drive_c/windows/system32/gdi32.dll"), b"wine64");
            put(&e.join("drive_c/windows/syswow64/gdi32.dll"), b"wine32");
            put(&e.join("user.reg"), USER.as_bytes());
            let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
            assert_eq!(r["enabled"], true, "{r}");
            e
        };
        let keep = |e: &Path| {
            install(e, "win64", &SET, None, Some(&w64), Some(&w32), copy).unwrap()["kept"] == true
        };
        let subs = subs("win64", Some(&w64), Some(&w32));
        // intact: kept (and the stamp lists what went where)
        let e = fresh("intact");
        let st: Value =
            serde_json::from_slice(&std::fs::read(stamp_path(&e, "gdi32")).unwrap()).unwrap();
        assert_eq!(
            st["files"]["syswow64"]["vmmate_gdi32_x86.dll"],
            h(b"x86"),
            "{st}"
        );
        assert!(installed_intact(&e, &subs, "gdi32"));
        assert!(keep(&e));
        // half set: system32 restored (marker and implementations gone), syswow64 ours
        let e = fresh("half");
        let s32 = e.join("drive_c/windows/system32");
        put(&s32.join("gdi32.dll"), b"wine64");
        for f in [
            "gdi32_wine.dll",
            "vmmate_gdi32_arm64.dll",
            "vmmate_gdi32_arm64ec.dll",
        ] {
            std::fs::remove_file(s32.join(f)).unwrap();
        }
        assert!(!installed_intact(&e, &subs, "gdi32"));
        // ... also with a stamp from before `files`
        let mut st: Value =
            serde_json::from_slice(&std::fs::read(stamp_path(&e, "gdi32")).unwrap()).unwrap();
        st.as_object_mut().unwrap().remove("files");
        st.as_object_mut().unwrap().remove("version");
        put(&stamp_path(&e, "gdi32"), st.to_string().as_bytes());
        assert!(!installed_intact(&e, &subs, "gdi32"));
        let r = install(&e, "win64", &SET, None, Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert_eq!(
            std::fs::read(e.join("drive_c/windows/syswow64/gdi32.dll")).unwrap(),
            b"wine32",
            "the half set is taken out"
        );
        // an implementation missing, or not the one installed
        let e = fresh("noimpl");
        std::fs::remove_file(e.join("drive_c/windows/syswow64/vmmate_gdi32_x86.dll")).unwrap();
        assert!(!installed_intact(&e, &subs, "gdi32"));
        assert!(!keep(&e));
        let e = fresh("badimpl");
        put(
            &e.join("drive_c/windows/syswow64/vmmate_gdi32_x86.dll"),
            b"x87",
        );
        assert!(!installed_intact(&e, &subs, "gdi32"));
        // version 2: files required, bounded, and covering every
        // implementation the front forwards to
        let e = fresh("v2");
        let sp = stamp_path(&e, "gdi32");
        let st: Value = serde_json::from_slice(&std::fs::read(&sp).unwrap()).unwrap();
        assert_eq!(st["version"], STAMP_VERSION);
        let w = e.join("drive_c/windows");
        let front = b"MZ vmmate_gdi32_x86.ScriptItemize\0vmmate_gdi32_y.ScriptShape\0";
        put(&w.join("syswow64/gdi32.dll"), front);
        put(&w.join("syswow64/vmmate_gdi32_y.dll"), b"y");
        let mut st2 = st.clone();
        st2["files"]["syswow64"]["gdi32.dll"] = json!(h(front));
        put(&sp, st2.to_string().as_bytes());
        assert!(
            !installed_intact(&e, &subs, "gdi32"),
            "an unlisted forwarded implementation"
        );
        st2["files"]["syswow64"]["vmmate_gdi32_y.dll"] = json!(h(b"y"));
        put(&sp, st2.to_string().as_bytes());
        assert!(installed_intact(&e, &subs, "gdi32"));
        let mut many = st2.clone();
        for k in 0..MAX_STAMP_FILES {
            let n = format!("vmmate_gdi32_extra{k}.dll");
            put(&w.join("syswow64").join(&n), b"z");
            many["files"]["syswow64"][&n] = json!(h(b"z"));
        }
        put(&sp, many.to_string().as_bytes());
        assert!(
            !installed_intact(&e, &subs, "gdi32"),
            "more files than a set has"
        );
        let mut nofiles = st2.clone();
        nofiles.as_object_mut().unwrap().remove("files");
        put(&sp, nofiles.to_string().as_bytes());
        assert!(
            !installed_intact(&e, &subs, "gdi32"),
            "a version-2 stamp without files"
        );
        // a stamp from before `files`: the front's forwarders name the implementations
        let e = fresh("legacy");
        let mut st: Value =
            serde_json::from_slice(&std::fs::read(stamp_path(&e, "gdi32")).unwrap()).unwrap();
        st.as_object_mut().unwrap().remove("files");
        st.as_object_mut().unwrap().remove("version");
        put(&stamp_path(&e, "gdi32"), st.to_string().as_bytes());
        let w = e.join("drive_c/windows");
        put(
            &w.join("system32/gdi32.dll"),
            b"MZ vmmate_gdi32_arm64.ScriptItemize\0vmmate_gdi32_arm64ec.ScriptShape\0",
        );
        put(
            &w.join("syswow64/gdi32.dll"),
            b"MZ vmmate_gdi32_x86.ScriptItemize\0",
        );
        assert!(installed_intact(&e, &subs, "gdi32"));
        std::fs::remove_file(w.join("system32/vmmate_gdi32_arm64ec.dll")).unwrap();
        assert!(!installed_intact(&e, &subs, "gdi32"));
        // a front that names no implementation: not provably whole
        put(&w.join("system32/vmmate_gdi32_arm64ec.dll"), b"ec");
        assert!(installed_intact(&e, &subs, "gdi32"));
        put(&w.join("syswow64/gdi32.dll"), b"MZ vmmate_gdi32_");
        assert!(!installed_intact(&e, &subs, "gdi32"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn forwarders_name_the_implementations() {
        let f = b"x vmmate_gdi32_x86.A\0vmmate_gdi32_x86.B\0vmmate_gdi32_ec.C vmmate_gdi32_ vmmate_gdi32_.D vmmate_gdi32_x";
        let got: Vec<_> = forwarded_impls(f, "gdi32").into_iter().collect();
        assert_eq!(got, ["vmmate_gdi32_ec.dll", "vmmate_gdi32_x86.dll"]);
    }

    #[test]
    fn files_must_match_the_manifest() {
        let root = tmp("b");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        put(
            &s.join("gdi32/system32/vmmate_gdi32_arm64.dll"),
            b"tampered",
        );
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert!(r["reason"].as_str().unwrap().contains("sha256"), "{r}");
        let s32 = e.join("drive_c/windows/system32");
        assert_eq!(std::fs::read(s32.join("gdi32.dll")).unwrap(), b"wine64");
        assert!(!s32.join("vmmate_gdi32_arm64.dll").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn someone_elses_override_wins_and_is_reported() {
        let root = tmp("c");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        let theirs =
            crate::media::set_value(USER, OVERRIDES, "gdi32", Some("\"gdi32\"=\"builtin\""), 1);
        put(&e.join("user.reg"), theirs.as_bytes());
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert!(r["reason"].as_str().unwrap().contains("DllOverrides"));
        let s32 = e.join("drive_c/windows/system32");
        assert_eq!(std::fs::read(s32.join("gdi32.dll")).unwrap(), b"wine64");
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(user.contains("\"gdi32\"=\"builtin\""), "theirs stays");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restores_only_from_the_engine() {
        let root = tmp("d");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true);
        let s32 = e.join("drive_c/windows/system32");
        // the guest's own copy is never the source, even with the engine gone
        put(&s32.join("gdi32_wine.dll"), b"guest-written");
        let gone = root.join("no-engine");
        let r = install(&e, "win64", &OFF, Some(&s), Some(&gone), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false);
        assert_eq!(
            std::fs::read(s32.join("gdi32.dll")).unwrap(),
            b"front64 vmmate_gdi32_"
        );
        assert!(r["copied"].to_string().contains("not restored"), "{r}");
        // a link in the guest's directory is not a set's marker either
        std::fs::remove_file(s32.join("gdi32_wine.dll")).unwrap();
        std::os::unix::fs::symlink(w64.join("gdi32.dll"), s32.join("gdi32_wine.dll")).unwrap();
        let r = install(&e, "win64", &OFF, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert!(
            !r["copied"].to_string().contains("system32: restored"),
            "{r}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cold_start_follows_an_engine_reinstall() {
        let root = tmp("e");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        // the switch is off now: a set the environment has stays until the engine changes
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true);
        let r = refresh(&e, "win64", &OFF, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert!(r.is_none(), "unchanged engine: nothing to do");
        // touched, same bytes: nothing either
        put(&w64.join("gdi32.dll"), b"wine64");
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(w64.join("gdi32.dll"))
            .unwrap()
            .set_modified(t)
            .unwrap();
        let r = refresh(&e, "win64", &OFF, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert!(r.is_none());
        let s32 = e.join("drive_c/windows/system32");
        assert_eq!(
            std::fs::read(s32.join("gdi32.dll")).unwrap(),
            b"front64 vmmate_gdi32_"
        );
        // a new engine with a set rebuilt for it: installed again
        put(&w64.join("gdi32.dll"), b"wine64-new");
        let s2 = sets(&root.join("new"), b"wine64-new");
        let r = refresh(&e, "win64", &OFF, Some(&s2), Some(&w64), Some(&w32), copy)
            .unwrap()
            .unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        assert_eq!(
            std::fs::read(s32.join("gdi32_wine.dll")).unwrap(),
            b"wine64-new"
        );
        // another engine, the set not rebuilt: taken out, the new engine's gdi32 back
        put(&w64.join("gdi32.dll"), b"wine64-newer");
        let r = refresh(&e, "win64", &SET, Some(&s2), Some(&w64), Some(&w32), copy)
            .unwrap()
            .unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert_eq!(
            std::fs::read(s32.join("gdi32.dll")).unwrap(),
            b"wine64-newer"
        );
        assert!(!s32.join("gdi32_wine.dll").exists());
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(!user.contains("\"gdi32\""));
        // nothing installed: nothing to do
        let r = refresh(&e, "win64", &SET, Some(&s2), Some(&w64), Some(&w32), copy).unwrap();
        assert!(r.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn override_kept_when_someone_else_set_it() {
        let u = set_override(USER, "gdi32", true);
        assert!(u.contains("\"gdi32\"=\"native,builtin\""));
        assert!(!other_override(&u, "gdi32", true));
        assert!(other_override(&u, "gdi32", false), "ours only with the set");
        assert_eq!(
            set_override(&u, "gdi32", false),
            set_override(USER, "gdi32", false)
        );
        let theirs = set_override(USER, "mscoree", true);
        assert_eq!(theirs, USER, "a value somebody else set stays");
        assert!(other_override(USER, "mscoree", true));
    }

    /// An earlier set's implementation is removed only once the new front (which no
    /// longer loads it) is in place.
    #[test]
    fn stale_impls_go_after_the_new_front() {
        let root = tmp("f");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        let s32 = e.join("drive_c/windows/system32");
        put(&s32.join("vmmate_gdi32_old.dll"), b"old");
        let seen = RefCell::new(None);
        let rec = |f: &Path, t: &Path| {
            if t == s32.join("gdi32.dll") {
                *seen.borrow_mut() = Some(s32.join("vmmate_gdi32_old.dll").is_file());
            }
            std::fs::copy(f, t)
        };
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), rec).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        assert_eq!(*seen.borrow(), Some(true), "old impl kept until the front");
        assert!(!s32.join("vmmate_gdi32_old.dll").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A copy failing half-way (syswow64's front) takes the set out of both
    /// directories; when even that fails, no stamp is left and the next cold start installs
    /// again.
    #[test]
    fn interrupted_install_is_undone_or_retried() {
        let root = tmp("g");
        let e = env(&root);
        let (w64, w32) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        let s32 = e.join("drive_c/windows/system32");
        let wow = e.join("drive_c/windows/syswow64");
        let fail_wow_front = |f: &Path, t: &Path| {
            if t == wow.join("gdi32.dll") && f.starts_with(&s) {
                return Err(std::io::Error::other("disk full"));
            }
            std::fs::copy(f, t)
        };
        assert!(
            install(
                &e,
                "win64",
                &SET,
                Some(&s),
                Some(&w64),
                Some(&w32),
                fail_wow_front
            )
            .is_err()
        );
        assert_eq!(std::fs::read(s32.join("gdi32.dll")).unwrap(), b"wine64");
        assert_eq!(std::fs::read(wow.join("gdi32.dll")).unwrap(), b"wine32");
        assert!(!s32.join("gdi32_wine.dll").exists());
        assert!(!s32.join("vmmate_gdi32_arm64.dll").exists());
        assert!(!wow.join("gdi32_wine.dll").exists());
        assert!(!stamp_path(&e, "gdi32").exists());
        // the restore fails too: system32 keeps the new front, syswow64 Wine's; no stamp
        let n = std::cell::Cell::new(0);
        let fail_after_6 = |f: &Path, t: &Path| {
            n.set(n.get() + 1);
            if n.get() > 6 {
                return Err(std::io::Error::other("disk full"));
            }
            std::fs::copy(f, t)
        };
        assert!(
            install(
                &e,
                "win64",
                &SET,
                Some(&s),
                Some(&w64),
                Some(&w32),
                fail_after_6
            )
            .is_err()
        );
        assert!(!stamp_path(&e, "gdi32").exists());
        assert!(s32.join("gdi32_wine.dll").is_file());
        // the next cold start (switch off now: the environment keeps what it has) retries
        let r = refresh(&e, "win64", &OFF, Some(&s), Some(&w64), Some(&w32), copy)
            .unwrap()
            .unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        assert_eq!(
            std::fs::read(s32.join("gdi32.dll")).unwrap(),
            b"front64 vmmate_gdi32_"
        );
        assert_eq!(
            std::fs::read(wow.join("gdi32.dll")).unwrap(),
            b"front32 vmmate_gdi32_"
        );
        assert!(stamp_path(&e, "gdi32").is_file());
        let r = refresh(&e, "win64", &OFF, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert!(r.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An engine without i386 gdi32 and a set without syswow64: a cold start finds
    /// nothing changed (it reinstalled at every start).
    #[test]
    fn engine_without_i386_module_is_stable() {
        let root = tmp("h");
        let e = env(&root);
        let (w64, _) = engine(&root, b"wine64");
        let s = sets(&root, b"wine64");
        std::fs::remove_dir_all(s.join("gdi32/syswow64")).unwrap();
        let no32 = root.join("engine/no-i386");
        let r = install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&no32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        for _ in 0..2 {
            let r = refresh(&e, "win64", &SET, Some(&s), Some(&w64), Some(&no32), copy).unwrap();
            assert!(r.is_none(), "{r:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A ucrtbase set (system32 only, as build-module.py makes the CRT sets) and its engine.
    fn crt(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let s = root.join("modules");
        let u = s.join("ucrtbase");
        put(
            &u.join("system32/ucrtbase.dll"),
            b"crtfront vmmate_ucrtbase_",
        );
        put(&u.join("system32/vmmate_ucrtbase_arm64.dll"), b"crt64");
        put(&u.join("system32/ucrtbase_wine.dll"), b"wineucrt");
        let manifest = json!({"module": "ucrtbase", "faces": {
            "aarch64": {"impl": "vmmate_ucrtbase_arm64.dll", "impl_sha256": h(b"crt64"), "front_sha256": h(b"crtfront vmmate_ucrtbase_")},
        }});
        put(&u.join("manifest.json"), manifest.to_string().as_bytes());
        let w64 = root.join("engine/aarch64-windows");
        let w32 = root.join("engine/i386-windows");
        put(&w64.join("ucrtbase.dll"), b"wineucrt");
        std::fs::create_dir_all(&w32).unwrap();
        (s, w64, w32)
    }

    const CRT: Set = Set {
        module: "ucrtbase",
        switch: "CRT_TEST_UNSET_SWITCH",
        rollout: Rollout::On,
    };
    const CRT_OFF: Set = Set {
        rollout: Rollout::Off,
        ..CRT
    };
    const WINETRICKS: &str = "\"ucrtbase\"=\"native,builtin\"";

    /// Winetricks' vcrun2015+ override is byte for byte ours; with
    /// no set of ours in the environment it is the user's: switched off, it stays; switched on,
    /// it wins.
    #[test]
    fn winetricks_override_without_our_set_stays() {
        let root = tmp("i");
        let e = env(&root);
        let (s, w64, w32) = crt(&root);
        let s32 = e.join("drive_c/windows/system32");
        put(&s32.join("ucrtbase.dll"), b"wineucrt");
        let theirs = crate::media::set_value(USER, OVERRIDES, "ucrtbase", Some(WINETRICKS), 1);
        put(&e.join("user.reg"), theirs.as_bytes());
        let r = install(
            &e,
            "win64",
            &CRT_OFF,
            Some(&s),
            Some(&w64),
            Some(&w32),
            copy,
        )
        .unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert_eq!(r["registry_changed"], json!([]), "{r}");
        assert_eq!(std::fs::read_to_string(e.join("user.reg")).unwrap(), theirs);
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert!(
            r["reason"].as_str().unwrap().contains("DllOverrides"),
            "{r}"
        );
        assert_eq!(std::fs::read_to_string(e.join("user.reg")).unwrap(), theirs);
        assert_eq!(
            std::fs::read(s32.join("ucrtbase.dll")).unwrap(),
            b"wineucrt"
        );
        assert!(!s32.join("ucrtbase_wine.dll").exists());
        // ours (installed by us) is still removed when switched off
        put(&e.join("user.reg"), USER.as_bytes());
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "a reinstall keeps its own line: {r}");
        let r = install(
            &e,
            "win64",
            &CRT_OFF,
            Some(&s),
            Some(&w64),
            Some(&w32),
            copy,
        )
        .unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(!user.contains("\"ucrtbase\""), "{user}");
        assert_eq!(
            std::fs::read(s32.join("ucrtbase.dll")).unwrap(),
            b"wineucrt"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A vcredist-style base (native ucrtbase.dll in system32, with or without
    /// winetricks' override) is left as it is when the set is switched on; a Wine builtin of an
    /// older engine is Wine's module and is replaced.
    #[test]
    fn vcredist_native_module_is_never_overwritten() {
        let root = tmp("j");
        let e = env(&root);
        let (s, w64, w32) = crt(&root);
        let s32 = e.join("drive_c/windows/system32");
        let native = b"MZ\x90\0 vcredist ucrtbase 10.0.19041".to_vec();
        put(&s32.join("ucrtbase.dll"), &native);
        for user in [
            USER.to_string(),
            crate::media::set_value(USER, OVERRIDES, "ucrtbase", Some(WINETRICKS), 1),
        ] {
            put(&e.join("user.reg"), user.as_bytes());
            let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
            assert_eq!(r["enabled"], false, "{r}");
            assert_eq!(r["copied"], json!([]), "{r}");
            assert_eq!(std::fs::read(s32.join("ucrtbase.dll")).unwrap(), native);
            assert!(!s32.join("ucrtbase_wine.dll").exists());
            assert!(!s32.join("vmmate_ucrtbase_arm64.dll").exists());
            assert!(!stamp_path(&e, "ucrtbase").exists());
            assert_eq!(std::fs::read_to_string(e.join("user.reg")).unwrap(), user);
            // and switched off, nothing is restored over it either
            let r = install(
                &e,
                "win64",
                &CRT_OFF,
                Some(&s),
                Some(&w64),
                Some(&w32),
                copy,
            )
            .unwrap();
            assert_eq!(r["registry_changed"], json!([]), "{r}");
            assert_eq!(std::fs::read(s32.join("ucrtbase.dll")).unwrap(), native);
        }
        // the reason names the module when no override decides first
        put(&e.join("user.reg"), USER.as_bytes());
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert!(
            r["reason"].as_str().unwrap().contains("not Wine's module"),
            "{r}"
        );
        // a link is not Wine's module either
        std::fs::remove_file(s32.join("ucrtbase.dll")).unwrap();
        std::os::unix::fs::symlink(w64.join("ucrtbase.dll"), s32.join("ucrtbase.dll")).unwrap();
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        // an installer's native module over our front: a reinstall leaves it, switched off it
        // stays too (the set's files and the override go)
        std::fs::remove_file(s32.join("ucrtbase.dll")).unwrap();
        put(&s32.join("ucrtbase.dll"), b"wineucrt");
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        put(&s32.join("ucrtbase.dll"), &native);
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert_eq!(std::fs::read(s32.join("ucrtbase.dll")).unwrap(), native);
        let r = install(
            &e,
            "win64",
            &CRT_OFF,
            Some(&s),
            Some(&w64),
            Some(&w32),
            copy,
        )
        .unwrap();
        assert!(r["copied"].to_string().contains("system32: kept"), "{r}");
        assert_eq!(std::fs::read(s32.join("ucrtbase.dll")).unwrap(), native);
        assert!(!s32.join("ucrtbase_wine.dll").exists());
        assert!(!s32.join("vmmate_ucrtbase_arm64.dll").exists());
        // the override that loads the kept native module stays; it is
        // the user's now: the next switch-off leaves it, a switch-on yields to it
        let user = std::fs::read_to_string(e.join("user.reg")).unwrap();
        assert!(user.contains(WINETRICKS), "{user}");
        assert_eq!(r["registry_changed"], json!([]), "{r}");
        let r = install(
            &e,
            "win64",
            &CRT_OFF,
            Some(&s),
            Some(&w64),
            Some(&w32),
            copy,
        )
        .unwrap();
        assert_eq!(r["registry_changed"], json!([]), "{r}");
        assert!(
            std::fs::read_to_string(e.join("user.reg"))
                .unwrap()
                .contains(WINETRICKS)
        );
        put(&e.join("user.reg"), USER.as_bytes());
        // an older engine's builtin: replaced by the front
        std::fs::remove_file(s32.join("ucrtbase.dll")).unwrap();
        let mut old = vec![0u8; 0x40];
        old.extend_from_slice(b"Wine builtin DLL older engine");
        put(&s32.join("ucrtbase.dll"), &old);
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        assert_eq!(
            std::fs::read(s32.join("ucrtbase.dll")).unwrap(),
            b"crtfront vmmate_ucrtbase_"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A switch-off interrupted after system32 (the installer's module
    /// kept there and its marker gone, syswow64's marker still in place) keeps the override that
    /// loads that module on the next switch-off.
    #[test]
    fn interrupted_take_out_keeps_the_override() {
        let root = tmp("m");
        let e = env(&root);
        let (s, w64, w32) = crt(&root);
        let s32 = e.join("drive_c/windows/system32");
        let s64 = e.join("drive_c/windows/syswow64");
        put(&s32.join("ucrtbase.dll"), b"wineucrt");
        put(&e.join("user.reg"), USER.as_bytes());
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        assert!(s32.join("ucrtbase_wine.dll").exists(), "{r}");
        // syswow64 holds the set too (Wine's module and its marker)
        put(&w32.join("ucrtbase.dll"), b"wineucrt32");
        put(&s64.join("ucrtbase.dll"), b"wineucrt32");
        put(&s64.join("ucrtbase_wine.dll"), b"wineucrt32");
        let native = b"MZ vcredist ucrtbase".to_vec();
        put(&s32.join("ucrtbase.dll"), &native);
        // the interrupted take-out: system32 done (module kept, implementation and marker
        // gone), syswow64 untouched
        std::fs::remove_file(s32.join("vmmate_ucrtbase_arm64.dll")).unwrap();
        std::fs::remove_file(s32.join("ucrtbase_wine.dll")).unwrap();
        let r = install(
            &e,
            "win64",
            &CRT_OFF,
            Some(&s),
            Some(&w64),
            Some(&w32),
            copy,
        )
        .unwrap();
        assert_eq!(r["registry_changed"], json!([]), "{r}");
        assert!(
            std::fs::read_to_string(e.join("user.reg"))
                .unwrap()
                .contains(WINETRICKS)
        );
        assert_eq!(std::fs::read(s32.join("ucrtbase.dll")).unwrap(), native);
        assert!(!s64.join("ucrtbase_wine.dll").exists(), "{r}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stamp without the set's marker (left over, or copied in with a
    /// base) does not make the user's identical native,builtin line ours.
    #[test]
    fn stamp_alone_does_not_claim_the_override() {
        let root = tmp("k");
        let e = env(&root);
        let (s, w64, w32) = crt(&root);
        let s32 = e.join("drive_c/windows/system32");
        put(&s32.join("ucrtbase.dll"), b"wineucrt");
        let theirs = crate::media::set_value(USER, OVERRIDES, "ucrtbase", Some(WINETRICKS), 1);
        put(&e.join("user.reg"), theirs.as_bytes());
        put(&stamp_path(&e, "ucrtbase"), br#"{"complete":true}"#);
        let r = install(
            &e,
            "win64",
            &CRT_OFF,
            Some(&s),
            Some(&w64),
            Some(&w32),
            copy,
        )
        .unwrap();
        assert_eq!(r["registry_changed"], json!([]), "{r}");
        assert_eq!(std::fs::read_to_string(e.join("user.reg")).unwrap(), theirs);
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        assert!(
            r["reason"].as_str().unwrap().contains("DllOverrides"),
            "{r}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A native module over our front refuses the reinstall after an
    /// engine change once; the refusal is stamped against that engine, so later cold starts
    /// do nothing until the engine changes again.
    #[test]
    fn refused_refresh_is_recorded_once() {
        let root = tmp("l");
        let e = env(&root);
        let (s, w64, w32) = crt(&root);
        let s32 = e.join("drive_c/windows/system32");
        put(&s32.join("ucrtbase.dll"), b"wineucrt");
        put(&e.join("user.reg"), USER.as_bytes());
        let r = install(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert_eq!(r["enabled"], true, "{r}");
        let native = b"MZ vcredist ucrtbase".to_vec();
        put(&s32.join("ucrtbase.dll"), &native);
        // a new engine and a set rebuilt for it
        put(&w64.join("ucrtbase.dll"), b"wineucrt-new");
        put(
            &s.join("ucrtbase/system32/ucrtbase_wine.dll"),
            b"wineucrt-new",
        );
        let r = refresh(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy)
            .unwrap()
            .unwrap();
        assert_eq!(r["enabled"], false, "{r}");
        let stamp: Value =
            serde_json::from_slice(&std::fs::read(stamp_path(&e, "ucrtbase")).unwrap()).unwrap();
        assert!(
            stamp["refused"]
                .as_str()
                .unwrap()
                .contains("not Wine's module"),
            "{stamp}"
        );
        let r = refresh(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert!(r.is_none(), "refused once for this engine: {r:?}");
        assert_eq!(std::fs::read(s32.join("ucrtbase.dll")).unwrap(), native);
        // the next engine change checks again
        put(&w64.join("ucrtbase.dll"), b"wineucrt-newer");
        put(
            &s.join("ucrtbase/system32/ucrtbase_wine.dll"),
            b"wineucrt-newer",
        );
        let r = refresh(&e, "win64", &CRT, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
        assert!(r.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The C runtime sets are on by default, `VMMATE_CRT=0` turns both off.
    #[test]
    fn crt_sets_default_on_and_follow_the_switch() {
        for m in ["ucrtbase", "msvcrt"] {
            let set = SETS.iter().find(|s| s.module == m).unwrap();
            assert_eq!(set.switch, "CRT");
            assert!(set.wanted_by(None), "{m} on by default");
            assert!(set.wanted_by(Some("1")));
            assert!(!set.wanted_by(Some("0")), "{m}: VMMATE_CRT=0");
            assert!(!set.wanted_by(Some(" 0\n")));
        }
    }

    /// system.reg after `regsvr32 gdi32.dll` through a front whose Wine half self-registered
    /// (the shape comreg-probe.py saw for dsound: both views, REG_SZ; one REG_EXPAND_SZ).
    const SYSTEM: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n\
[Software\\\\Classes\\\\CLSID\\\\{11111111-0000-0000-0000-000000000000}\\\\InprocServer32] 1793007405\n\
#time=1dd5aec2721b144\n@=\"C:\\\\windows\\\\system32\\\\gdi32_wine.dll\"\n\"ThreadingModel\"=\"Both\"\n\n\
[Software\\\\Classes\\\\CLSID\\\\{22222222-0000-0000-0000-000000000000}\\\\InprocServer32] 1793007405\n\
@=str(2):\"C:\\\\windows\\\\system32\\\\GDI32_WINE.DLL\"\n\n\
[Software\\\\Classes\\\\Wow6432Node\\\\CLSID\\\\{11111111-0000-0000-0000-000000000000}\\\\InprocServer32] 1793007405\r\n\
@=\"C:\\\\windows\\\\syswow64\\\\gdi32_wine.dll\"\r\n\n\
[Software\\\\Classes\\\\CLSID\\\\{33333333-0000-0000-0000-000000000000}\\\\InprocServer32] 1793007405\n\
@=\"C:\\\\windows\\\\system32\\\\quartz.dll\"\n\n\
[Software\\\\Classes\\\\CLSID\\\\{44444444-0000-0000-0000-000000000000}\\\\LocalServer32] 1793007405\n\
@=\"C:\\\\windows\\\\system32\\\\gdi32_wine.dll\"\n\n\
[Software\\\\Wine\\\\Other] 1793007405\n@=\"C:\\\\windows\\\\system32\\\\gdi32_wine.dll\"\n";

    #[test]
    fn class_servers_point_back_at_the_module() {
        let new = repair_class_servers(SYSTEM, "gdi32").unwrap();
        assert!(
            new.contains("@=\"C:\\\\windows\\\\system32\\\\gdi32.dll\"\n\"ThreadingModel\""),
            "{new}"
        );
        assert!(
            new.contains("@=str(2):\"C:\\\\windows\\\\system32\\\\GDI32.DLL\"\n"),
            "{new}"
        );
        assert!(
            new.contains("@=\"C:\\\\windows\\\\syswow64\\\\gdi32.dll\"\r\n"),
            "{new}"
        );
        assert!(new.contains("quartz.dll"));
        // only InprocServer32 keys of classes: the other two values stay
        assert_eq!(new.matches("gdi32_wine.dll").count(), 2, "{new}");
        assert_eq!(new.len(), SYSTEM.len() - 3 * "_wine".len());
        assert_eq!(
            repair_class_servers(&new, "gdi32").map(|_| ()),
            None,
            "nothing left to do"
        );
        assert_eq!(
            repair_class_servers(SYSTEM, "dsound"),
            None,
            "another module's values"
        );
        assert_eq!(repair_class_servers(SYSTEM, ""), None);
    }

    #[test]
    fn install_and_take_out_repair_class_servers() {
        for (name, set) in [("reg-on", &SET), ("reg-off", &OFF)] {
            let root = tmp(name);
            let e = env(&root);
            let (w64, w32) = engine(&root, b"wine64");
            let s = sets(&root, b"wine64");
            if set.default_on() {
                put(&e.join("system.reg"), SYSTEM.as_bytes());
            } else {
                // installed, then a registration through the front, then switched off
                install(&e, "win64", &SET, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
                put(&e.join("system.reg"), SYSTEM.as_bytes());
            }
            let r = install(&e, "win64", set, Some(&s), Some(&w64), Some(&w32), copy).unwrap();
            assert_eq!(r["enabled"], set.default_on(), "{r}");
            assert!(
                r["registry_changed"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == "system.reg"),
                "{r}"
            );
            let sys = std::fs::read_to_string(e.join("system.reg")).unwrap();
            assert_eq!(sys.matches("gdi32_wine.dll").count(), 2, "{sys}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
