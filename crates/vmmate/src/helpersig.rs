//! The code-signature gate on the helper executables the controller starts (the presenter,
//! the pads service, the environment host and egress proxy copies of the controller, the
//! freeze leader copy). A child that does not disclaim responsibility carries vmmate's privacy
//! (TCC) grants, and every helper runs outside the sandbox with guest-facing pipes, so a
//! bundled controller starts only executables signed with its own Developer ID team, each with
//! its own signing identifier (`<bundle id>.<file name>`, package.sh's `--prefix "<bundle id>."`;
//! the controller `Contents/MacOS/vmmate` itself is `<bundle id>.vmmate`, so the prefix is the
//! controller's identifier without its last dot component).
//!
//! The kernel's record of the running image (csops: its team and cdhash) is pinned at the start
//! of `main` ([`init`], microseconds); the mode is decided from it once, on the first helper
//! check (the static check of the program file hashes its pages): the file on disk must be the
//! pinned image, never trusted on its own. A running image without a team (cargo's ad-hoc
//! linker signature), or with an Apple-issued signature of its team that is not Developer ID
//! (Apple Development), is a developer build: the gate is off and says so once on stderr,
//! except in a Developer ID package (`VMMATE_HELPERSIG_REQUIRED=1` at build time, set by
//! scripts/package.sh for a "Developer ID Application" identity), which never skips.
//! Anything else that is not a readable Developer ID signature refuses every helper (fail
//! closed). No keychain item and no network is used, so the checks can never prompt.
//!
//! Prior art and limits: STATE-presenter-sig.md (Chromium's ProcessRequirement, Apple's
//! launch constraints as the next step that also closes the check-to-exec window).

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use vmmate_update::codesign::{self, SelfSigning};

use crate::error::{Error, Result};

/// A packaged build: the gate never skips (scripts/package.sh builds with it).
const REQUIRED: bool = match option_env!("VMMATE_HELPERSIG_REQUIRED") {
    Some(v) => matches!(v.as_bytes(), b"1"),
    None => false,
};

/// Which helper a program must be: its signing identifier follows from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Helper {
    /// The controller itself (its copies, its own re-exec): the controller's identifier.
    Controller,
    Presenter,
    Pads,
    Leader,
    /// The external-volume helper (XV1, `crate::xvol`).
    Volumes,
}

impl Helper {
    /// The file name package.sh signs it under (`--prefix "<bundle id>."`).
    fn file_name(self) -> Option<&'static str> {
        match self {
            Helper::Controller => None,
            Helper::Presenter => Some("vmmate-present"),
            Helper::Pads => Some(crate::pads::PADS_BIN),
            Helper::Leader => Some(crate::leader::LEADER_BIN),
            Helper::Volumes => Some(crate::xvol::HELPER_NAME),
        }
    }
}

/// What the gate does in this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Developer ID controller: helpers must be signed by `team`, with identifiers derived
    /// from `identifier` (the controller's own; None only in tests: team only).
    Enforce {
        team: String,
        identifier: Option<String>,
    },
    /// Not a usable Developer ID signature: every helper is refused.
    Refuse(String),
    /// Developer build: no check.
    Skip,
}

impl Mode {
    fn of(s: SelfSigning, required: bool) -> Mode {
        match s {
            // helpers are `<prefix>.<file>`: the controller's identifier must have a prefix
            SelfSigning::DeveloperId { identifier, .. } if !identifier.contains('.') => {
                Mode::Refuse(format!(
                    "the controller's signing identifier {identifier:?} has no bundle prefix"
                ))
            }
            SelfSigning::DeveloperId { team, identifier } => Mode::Enforce {
                team,
                identifier: Some(identifier),
            },
            SelfSigning::NotDeveloperId(why) if required => Mode::Refuse(format!(
                "a packaged controller without a Developer ID signature: {why}"
            )),
            SelfSigning::NotDeveloperId(_) => Mode::Skip,
            SelfSigning::Unknown(why) => Mode::Refuse(why),
        }
    }

    /// The signing identifier `helper` must have, if this mode pins one.
    fn identifier_of(&self, helper: Helper) -> Option<String> {
        let Mode::Enforce {
            identifier: Some(id),
            ..
        } = self
        else {
            return None;
        };
        Some(match helper.file_name() {
            None => id.clone(),
            // `<bundle id>.vmmate` -> `<bundle id>.<file>` (Mode::of refuses a dotless id)
            Some(n) => format!("{}.{n}", id.rsplit_once('.').map_or(id.as_str(), |p| p.0)),
        })
    }
}

/// Pin the kernel's record of the running image now (called first thing in `main`, before any
/// thread or helper exists; three csops calls): a later swap of the program file cannot change
/// the mode, which is decided from this record on the first helper check.
pub fn init() {
    let _ = startup();
}

fn startup() -> &'static std::result::Result<codesign::KernelSelf, String> {
    static STARTUP: OnceLock<std::result::Result<codesign::KernelSelf, String>> = OnceLock::new();
    STARTUP.get_or_init(codesign::kernel_snapshot)
}

/// Whether helper signature checks are off (a development build: not Developer ID signed).
pub(crate) fn skipping() -> bool {
    matches!(mode(), Mode::Skip)
}

/// This process's mode, decided once, against the startup record.
fn mode() -> &'static Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    MODE.get_or_init(|| {
        let s = codesign::self_signing_pinned(startup());
        let m = Mode::of(s.clone(), REQUIRED);
        match (&m, &s) {
            (Mode::Skip, SelfSigning::NotDeveloperId(why)) => eprintln!(
                "vmmate: helper signature checks off: this controller is not Developer ID signed ({why}); a developer build"
            ),
            (Mode::Refuse(why), _) => eprintln!(
                "vmmate: this controller's own signature is not usable ({why}): every helper program is refused"
            ),
            _ => {}
        }
        m
    })
}

/// A file's identity: any write, rename or replace changes it (ctime cannot be set back).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileKey {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

fn key(p: &Path) -> Option<FileKey> {
    let m = std::fs::metadata(p).ok()?;
    m.is_file().then(|| FileKey {
        dev: m.dev(),
        ino: m.ino(),
        size: m.size(),
        mtime: (m.mtime(), m.mtime_nsec()),
        ctime: (m.ctime(), m.ctime_nsec()),
    })
}

type Passed = HashMap<(String, Option<String>, PathBuf, PathBuf), (FileKey, FileKey)>;

/// Checks that passed, by team, identifier, files and their identities.
fn passed() -> &'static Mutex<Passed> {
    static PASSED: OnceLock<Mutex<Passed>> = OnceLock::new();
    PASSED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn refused(path: &Path, why: impl std::fmt::Display) -> Error {
    Error::PolicyViolation(format!(
        "refusing to start {}: {why} (VMMate starts only its own signed helper programs; reinstall VMMate)",
        path.display()
    ))
}

/// Run `check` for (`src`, `copy`) unless it already passed for these exact files, and
/// remember a pass only if neither file changed while it ran.
fn cached(
    team: &str,
    ident: &Option<String>,
    src: &Path,
    copy: &Path,
    check: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let id = (
        team.to_string(),
        ident.clone(),
        src.to_path_buf(),
        copy.to_path_buf(),
    );
    let (Some(ks), Some(kc)) = (key(src), key(copy)) else {
        return Err(refused(copy, "not a regular file"));
    };
    let hit = passed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .is_some_and(|v| *v == (ks, kc));
    if hit {
        return Ok(());
    }
    check()?;
    if key(src) == Some(ks) && key(copy) == Some(kc) {
        passed()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (ks, kc));
    } else {
        return Err(refused(copy, "it changed while its signature was checked"));
    }
    Ok(())
}

/// Mark the controller's own copy at `path` in use (its mtime: `prune_copies` and leader
/// pruning go by age, in days). Touched at most hourly: a touch changes the file's ctime, so
/// the next start checks the copy again (no pass is carried across a change of identity).
pub(crate) fn touch(path: &Path) {
    let fresh = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(3600));
    if !fresh {
        let _ =
            std::fs::File::open(path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    }
}

/// Before exec of `helper` at `path`, a program shipped with the controller or a copy the
/// controller keeps where it validates (the leader copy), checked where it is.
pub(crate) fn verify(path: &Path, helper: Helper) -> Result<()> {
    verify_in(mode(), path, helper)
}

pub(crate) fn verify_in(mode: &Mode, path: &Path, helper: Helper) -> Result<()> {
    let team = match mode {
        Mode::Skip => return Ok(()),
        Mode::Refuse(why) => return Err(refused(path, why)),
        Mode::Enforce { team, .. } => team,
    };
    let ident = mode.identifier_of(helper);
    let path = &std::fs::canonicalize(path).map_err(|e| refused(path, e))?;
    cached(team, &ident, path, path, || {
        codesign::verify_helper(path, team, ident.as_deref())
            .map(drop)
            .map_err(|e| refused(path, e))
    })
}

/// The external-volume helper at `path` (XV1), before it is used:
/// the person's Removable Volumes grant follows its designated requirement, so any other
/// signature would be a new TCC subject that asks the person again and blocks sandboxd until
/// they answer (the 15:06 incident). A Developer ID controller's own `<prefix>.vmmate-volumes`
/// (as every helper); a developer build's must carry scripts/dev-sign.sh's signature
/// ([`crate::xvol::DEV_REQUIREMENT`], hardened runtime), never cargo's linker signature.
pub(crate) fn verify_volumes(path: &Path) -> Result<()> {
    verify_volumes_in(mode(), path)
}

pub(crate) fn verify_volumes_in(mode: &Mode, path: &Path) -> Result<()> {
    if *mode != Mode::Skip {
        return verify_in(mode, path, Helper::Volumes);
    }
    codesign::verify_executable(path, crate::xvol::DEV_REQUIREMENT)
        .map(drop)
        .map_err(|e| {
            Error::SandboxUnavailable(format!(
                "{} is not signed as the development helper ({e}): run scripts/dev-sign.sh after building, so its signature is the one the Removable Volumes permission was given to (docs/designs/xvol.md)",
                path.display()
            ))
        })
}

/// Before exec of `copy`, a byte copy the controller made of `helper` at `src` (its own main
/// executable in `<home>/libexec`, which cannot be validated out of its bundle: its Info.plist
/// binding fails there; the presenter in a generated `<name>.app`; the self-test probe):
/// `src` must pass [`verify`] and `copy` must have the same bytes.
pub(crate) fn verify_copy(src: &Path, copy: &Path, helper: Helper) -> Result<()> {
    verify_copy_in(mode(), src, copy, helper)
}

pub(crate) fn verify_copy_in(mode: &Mode, src: &Path, copy: &Path, helper: Helper) -> Result<()> {
    let team = match mode {
        Mode::Skip => return Ok(()),
        Mode::Refuse(why) => return Err(refused(copy, why)),
        Mode::Enforce { team, .. } => team,
    };
    let ident = mode.identifier_of(helper);
    let src = &std::fs::canonicalize(src).map_err(|e| refused(src, e))?;
    let copy_c = &std::fs::canonicalize(copy).map_err(|e| refused(copy, e))?;
    // the source is verified inside the pass: `cached` then requires both identities unchanged
    // from before the source check to after the compare (no swap between the two)
    cached(team, &ident, src, copy_c, || {
        match verify_in(mode, src, helper)
            .and_then(|()| same_bytes(src, copy_c).map_err(|e| refused(copy, e)))
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(refused(
                copy,
                format!("it is not a copy of {}", src.display()),
            )),
            Err(e) => Err(e),
        }
    })
}

/// Whether two files have the same bytes (streamed: a controller copy is tens of MB).
pub(crate) fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = read_full(&mut fa, &mut ba)?;
        let m = read_full(&mut fb, &mut bb)?;
        if n != m || ba[..n] != bb[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Developer ID signed helper of some installed app (not ours: tests sign nothing), with
    /// its team as its signature declares it.
    #[allow(
        clippy::disallowed_methods,
        reason = "Apple's codesign reading a third-party app's signature in a test"
    )]
    fn third_party_helper() -> Option<(PathBuf, String)> {
        let cands = [
            "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper",
            "/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper.app/Contents/MacOS/Code Helper",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ];
        cands.iter().map(PathBuf::from).find_map(|p| {
            let out = std::process::Command::new("/usr/bin/codesign")
                .arg("-dv")
                .arg(&p)
                .output()
                .ok()?;
            let t = String::from_utf8_lossy(&out.stderr);
            let team = t
                .lines()
                .find_map(|l| l.strip_prefix("TeamIdentifier="))?
                .trim()
                .to_string();
            (team.len() == 10).then_some((p, team))
        })
    }

    #[test]
    fn the_test_binary_is_a_developer_build() {
        // cargo's linker signature is ad-hoc: the gate is off, and nothing is refused
        assert_eq!(Mode::of(codesign::self_signing(), false), Mode::Skip);
        // a packaged build never skips
        assert!(matches!(
            Mode::of(codesign::self_signing(), true),
            Mode::Refuse(_)
        ));
        let me = std::env::current_exe().unwrap();
        verify_in(&Mode::Skip, &me, Helper::Controller).unwrap();
        verify_copy_in(
            &Mode::Skip,
            &me,
            Path::new("/nonexistent"),
            Helper::Controller,
        )
        .unwrap();
    }

    /// A developer build uses the external-volume helper only with dev-sign.sh's
    /// signature; cargo's linker signature (this test binary's) is refused, with the fix named,
    /// and so is everything in a controller whose own signature is unusable.
    #[test]
    fn the_volumes_helper_needs_the_dev_signature() {
        let me = std::env::current_exe().unwrap();
        let e = verify_volumes_in(&Mode::Skip, &me).unwrap_err();
        assert!(
            matches!(&e, Error::SandboxUnavailable(m) if m.contains("scripts/dev-sign.sh")),
            "{e}"
        );
        assert!(verify_volumes_in(&Mode::Refuse("no".into()), &me).is_err());
        assert!(verify_volumes_in(&Mode::Skip, Path::new("/nonexistent/vmmate-volumes")).is_err());
        assert!(
            crate::xvol::DEV_REQUIREMENT.starts_with(
                r#"identifier "ai.vmmate.dev.vmmate-volumes" and certificate leaf = H""#
            ),
            "dev-sign.sh's identifier"
        );
    }

    /// The identifiers package.sh gives (rc12 stage, `codesign -d`): controller
    /// `Contents/MacOS/vmmate` = com.oleg.vmmate.vmmate, helpers com.oleg.vmmate.<file>.
    #[test]
    fn helper_identifiers_follow_the_bundle_prefix() {
        let m = Mode::of(
            SelfSigning::DeveloperId {
                team: "FK4W6G9MQH".into(),
                identifier: "com.oleg.vmmate.vmmate".into(),
            },
            true,
        );
        for (h, want) in [
            (Helper::Controller, "com.oleg.vmmate.vmmate"),
            (Helper::Presenter, "com.oleg.vmmate.vmmate-present"),
            (Helper::Pads, "com.oleg.vmmate.vmmate-pads"),
            (Helper::Leader, "com.oleg.vmmate.vmmate-leader"),
            (Helper::Volumes, "com.oleg.vmmate.vmmate-volumes"),
        ] {
            assert_eq!(m.identifier_of(h).as_deref(), Some(want), "{h:?}");
        }
        let dotless = SelfSigning::DeveloperId {
            team: "FK4W6G9MQH".into(),
            identifier: "vmmate".into(),
        };
        assert!(matches!(Mode::of(dotless, false), Mode::Refuse(_)));
        // a developer build (Apple Development, ad-hoc) skips unless packaged
        let dev = SelfSigning::NotDeveloperId("Apple Development".into());
        assert_eq!(Mode::of(dev.clone(), false), Mode::Skip);
        assert!(matches!(Mode::of(dev, true), Mode::Refuse(_)));
    }

    /// The gate's requirements against a signed package stage, read-only (static validation,
    /// nothing signed): `VMMATE_TEST_SIGNED_STAGE=<...>/vmmate.app` cargo test -- --ignored.
    #[test]
    #[ignore = "needs a signed package stage (VMMATE_TEST_SIGNED_STAGE)"]
    #[allow(
        clippy::disallowed_methods,
        reason = "Apple's codesign reading the stage's signature in a test"
    )]
    fn a_signed_stage_passes_the_gate() {
        let app = PathBuf::from(std::env::var_os("VMMATE_TEST_SIGNED_STAGE").unwrap());
        let mac = app.join("Contents/MacOS");
        let ctl = mac.join("vmmate");
        let out = std::process::Command::new("/usr/bin/codesign")
            .arg("-dv")
            .arg(&ctl)
            .output()
            .unwrap();
        let t = String::from_utf8_lossy(&out.stderr).into_owned();
        let field = |k: &str| {
            t.lines()
                .find_map(|l| l.strip_prefix(k))
                .unwrap()
                .trim()
                .to_string()
        };
        let (team, identifier) = (field("TeamIdentifier="), field("Identifier="));
        let m = Mode::of(SelfSigning::DeveloperId { team, identifier }, true);
        for (file, h) in [
            ("vmmate", Helper::Controller),
            ("vmmate-present", Helper::Presenter),
            ("vmmate-pads", Helper::Pads),
            ("vmmate-leader", Helper::Leader),
        ] {
            let t0 = std::time::Instant::now();
            let r = verify_in(&m, &mac.join(file), h);
            println!(
                "{file}: {:?} wants {:?}: {:?} ({:.1} ms)",
                h,
                m.identifier_of(h),
                r.as_ref().map(drop).map_err(|e| e.to_string()),
                t0.elapsed().as_secs_f64() * 1e3
            );
            r.unwrap();
        }
        // a helper under another helper's identity is refused
        assert!(verify_in(&m, &mac.join("vmmate-pads"), Helper::Presenter).is_err());
        assert!(verify_in(&m, &mac.join("vmmate-statusbar"), Helper::Controller).is_err());
    }

    #[test]
    fn refuse_mode_refuses_everything() {
        let m = Mode::Refuse("no signature".into());
        let e = verify_in(&m, Path::new("/usr/bin/true"), Helper::Pads).unwrap_err();
        assert!(e.to_string().contains("no signature"), "{e}");
        assert!(
            verify_copy_in(
                &m,
                Path::new("/usr/bin/true"),
                Path::new("/usr/bin/true"),
                Helper::Controller
            )
            .is_err()
        );
    }

    #[test]
    fn enforce_takes_only_the_teams_signed_helpers() {
        let me = std::env::current_exe().unwrap();
        let ours = Mode::Enforce {
            team: "FK4W6G9MQH".into(),
            identifier: Some("com.oleg.vmmate.vmmate".into()),
        };
        // ad-hoc (cargo) and Apple's own programs are not the team's
        assert!(verify_in(&ours, &me, Helper::Controller).is_err());
        assert!(verify_in(&ours, Path::new("/usr/bin/true"), Helper::Pads).is_err());
        assert!(
            verify_in(
                &ours,
                Path::new("/nonexistent/vmmate-present"),
                Helper::Presenter
            )
            .is_err()
        );
        let Some((helper, team)) = third_party_helper() else {
            eprintln!("skipped: no Developer ID signed third-party helper installed");
            return;
        };
        let theirs = Mode::Enforce {
            team: team.clone(),
            identifier: None,
        };
        verify_in(&theirs, &helper, Helper::Presenter).unwrap();
        verify_in(&theirs, &helper, Helper::Presenter).unwrap(); // cached
        // the team's helper, but not the one asked for (its identifier is not ours.vmmate-pads)
        let pinned = Mode::Enforce {
            team,
            identifier: Some("com.example.vmmate".into()),
        };
        assert_eq!(
            pinned.identifier_of(Helper::Pads).as_deref(),
            Some("com.example.vmmate-pads")
        );
        assert_eq!(
            pinned.identifier_of(Helper::Controller).as_deref(),
            Some("com.example.vmmate")
        );
        assert!(verify_in(&pinned, &helper, Helper::Pads).is_err());
        let e = verify_in(&ours, &helper, Helper::Presenter).unwrap_err();
        assert!(e.to_string().contains("team"), "{e}");
    }

    #[test]
    fn a_copy_must_have_the_sources_bytes() {
        let Some((helper, team)) = third_party_helper() else {
            eprintln!("skipped: no Developer ID signed third-party helper installed");
            return;
        };
        let m = Mode::Enforce {
            team,
            identifier: None,
        };
        let dir = std::env::temp_dir().join(format!("helpersig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("helper-copy");
        crate::util::copy_program(&helper, &copy).unwrap();
        verify_copy_in(&m, &helper, &copy, Helper::Presenter).unwrap();
        // one byte changed (a new file: its identity changes, the cache cannot hide it)
        let mut b = std::fs::read(&copy).unwrap();
        let mid = b.len() / 2;
        b[mid] ^= 0xff;
        std::fs::remove_file(&copy).unwrap();
        std::fs::write(&copy, &b).unwrap();
        let e = verify_copy_in(&m, &helper, &copy, Helper::Presenter).unwrap_err();
        assert!(e.to_string().contains("not a copy"), "{e}");
        // and a copy of an unverifiable source is refused before any compare
        assert!(
            verify_copy_in(
                &m,
                &std::env::current_exe().unwrap(),
                &copy,
                Helper::Controller
            )
            .is_err()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn same_bytes_compares_content_and_length() {
        let dir = std::env::temp_dir().join(format!("helpersig-sb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = (dir.join("a"), dir.join("b"), dir.join("c"));
        let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        std::fs::write(&a, &big).unwrap();
        std::fs::write(&b, &big).unwrap();
        let mut d = big.clone();
        d[150_000] ^= 1;
        std::fs::write(&c, &d).unwrap();
        assert!(same_bytes(&a, &b).unwrap());
        assert!(!same_bytes(&a, &c).unwrap());
        std::fs::write(&c, &big[..1000]).unwrap();
        assert!(!same_bytes(&a, &c).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
