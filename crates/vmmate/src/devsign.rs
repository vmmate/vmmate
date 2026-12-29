//! Stable code identity for the controller's own copies in `<home>/libexec` (TP1, 2026-11-10;
//! development builds sign with the local identity `vmmate-dev`).
//!
//! A confined environment is spawned disclaimed, so macOS's privacy system (TCC) and App
//! Management charge everything it does to the environment host's copy of the controller
//! (`envhost::install_copy`). A linker-signed (ad-hoc) copy is identified by its path and its
//! bytes: every build was a new subject, so every build could put a new prompt or notice on the
//! person's screen, and an answer the person gave never held for the next build. The copy now
//! lives at one path, and in a development build it is re-signed with `vmmate-dev` under a fixed
//! identifier, so its designated requirement (`identifier "<id>" and certificate leaf = H"<vmmate-dev>"`)
//! is the same for every build and an answer holds.
//!
//! Copies are signed with the hardened runtime and the release controller's entitlements, under
//! identifiers of their own (never the dev-signed controller's `ai.vmmate.dev.vmmate`). Nothing
//! is signed when the controller is Developer ID signed (a release: its copies must keep its
//! exact bytes, `helpersig`), when the identity is not in the keychain, or with
//! `VMMATE_DEV_SIGN=0`. Signing never reads
//! or exports the key: `codesign` uses it in place, non-interactively (stdin closed, a time
//! limit), and a failure leaves the copy linker-signed as before.

use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The local development signing identity's name in the keychain.
const IDENTITY: &str = "vmmate-dev";
/// Longest a `security` or `codesign` call may take.
const LIMIT: Duration = Duration::from_secs(30);

/// Whether copies of this controller get re-signed: a development build (not Developer ID
/// signed), with `VMMATE_DEV_SIGN` not `0`. A controller dev-signed itself (scripts/dev-sign.sh,
/// `ai.vmmate.dev.vmmate`) still re-signs its copies under their own identifiers, so the host
/// never shares the controller's designated requirement and privacy grants.
pub fn wanted() -> bool {
    !vmmate_brand::var_os("VMMATE_DEV_SIGN").is_some_and(|v| v == "0")
        && crate::helpersig::skipping()
}

/// The entitlements a signed copy carries: the release controller's
/// (`allow-dyld-environment-variables`, so the hardened runtime keeps
/// `DIRHELPER_USER_DIR_SUFFIX` and the variables an engine needs; library validation still keeps
/// every non-platform dylib out, since the identity has no Team ID).
const ENTITLEMENTS: &str = include_str!("../release-entitlements.plist");

/// Re-sign the Mach-O file at `path` (a copy nothing runs yet) with the development identity
/// under `identifier`. False when not wanted, not a 64-bit Mach-O, the identity is missing, or
/// codesign failed (the file is then unchanged or still validly signed by the linker).
pub fn sign(path: &Path, identifier: &str) -> bool {
    if !wanted() || !is_macho64(path) {
        return false;
    }
    let Some(hash) = identity_hash() else {
        return false;
    };
    // the hardened runtime with library validation (CS_REQUIRE_LV; the entitlements keep the DYLD_
    // variables, so library validation is what refuses every non-platform dylib, as XV1d signs the
    // controller): a guest that execs the copy with DYLD_INSERT_LIBRARIES gets no code
    // into a process that carries the host's identity
    let ent = path.with_file_name(format!(".devsign-{}.plist", crate::env::new_id()));
    let ok = write_new(&ent, ENTITLEMENTS).is_ok()
        && run(
            Path::new("/usr/bin/codesign"),
            &[
                "--force".as_ref(),
                "--sign".as_ref(),
                hash.as_ref(),
                "--identifier".as_ref(),
                identifier.as_ref(),
                "--options".as_ref(),
                "runtime,library".as_ref(),
                "--entitlements".as_ref(),
                ent.as_os_str(),
                path.as_os_str(),
            ],
        )
        .is_some_and(|(st, _)| st);
    let _ = std::fs::remove_file(&ent);
    if !ok {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            eprintln!(
                "vmmate: warning: could not sign {} with {IDENTITY}: it keeps the linker's ad-hoc \
                 signature (macOS privacy answers will not hold across builds)",
                path.display()
            )
        });
    }
    ok
}

/// The SHA-1 of the `vmmate-dev` code-signing identity, if the keychain has a valid one
/// (`security find-identity` lists names and hashes only; no key is touched). Once per process.
fn identity_hash() -> Option<&'static str> {
    static HASH: OnceLock<Option<String>> = OnceLock::new();
    HASH.get_or_init(|| {
        let (ok, out) = run(
            Path::new("/usr/bin/security"),
            &[
                "find-identity".as_ref(),
                "-v".as_ref(),
                "-p".as_ref(),
                "codesigning".as_ref(),
            ],
        )?;
        if !ok {
            return None;
        }
        parse_identity(&out, IDENTITY)
    })
    .as_deref()
}

/// The hash on the `security find-identity -v` line naming exactly `name`
/// (`  3) 632CBC27... "vmmate-dev"`).
fn parse_identity(out: &str, name: &str) -> Option<String> {
    let quoted = format!("\"{name}\"");
    out.lines().find_map(|l| {
        let mut w = l.split_whitespace();
        let (_, hash, rest) = (w.next()?, w.next()?, w.collect::<Vec<_>>().join(" "));
        (rest == quoted && hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_string())
    })
}

/// Create `p` (a new file, never through a link) with `text`.
fn write_new(p: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)?
        .write_all(text.as_bytes())
}

fn is_macho64(path: &Path) -> bool {
    use std::io::Read;
    let mut m = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut m))
        .is_ok()
        && u32::from_le_bytes(m) == 0xfeed_facf
}

/// Run one of Apple's tools with stdin closed, killing it at the limit: (success, stdout).
#[allow(
    clippy::disallowed_methods,
    reason = "Apple's codesign and security on a copy the controller made, never guest input"
)]
fn run(prog: &Path, args: &[&std::ffi::OsStr]) -> Option<(bool, String)> {
    let mut c = crate::policy::clean_signal_mask(&mut std::process::Command::new(prog))
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = c.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut s);
        s
    });
    let end = Instant::now() + LIMIT;
    let st = loop {
        match c.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = c.kill();
                let _ = c.wait();
                break None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    Some((st?.success(), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_is_found_by_its_exact_name_only() {
        let out = "  1) CB56BCF15BEB1BA9D643B06177E6BBF904971291 \"Developer ID Application: X (FK4W6G9MQH)\"\n  \
                   2) 632CBC277ADDE171CE06636F77B3B5E924C706D5 \"vmmate-dev\"\n  \
                   3) 1111111111111111111111111111111111111111 \"vmmate-dev2\"\n     3 valid identities found\n";
        assert_eq!(
            parse_identity(out, "vmmate-dev").as_deref(),
            Some("632CBC277ADDE171CE06636F77B3B5E924C706D5")
        );
        assert_eq!(parse_identity(out, "vmmate"), None);
        assert_eq!(
            parse_identity("  0 valid identities found\n", "vmmate-dev"),
            None
        );
    }

    /// Signs a copy of a system tool when this Mac has the identity (non-interactive: the
    /// local keychain setup); otherwise only checks that nothing is signed.
    #[test]
    fn a_copy_gets_the_fixed_identifier_and_the_development_leaf() {
        let d = std::env::temp_dir().join(format!("vmmate-devsign-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("t");
        // (a thin arm64e image: the system's tools are universal binaries, which are not signed here)
        let thin = run(
            Path::new("/usr/bin/lipo"),
            &[
                "/usr/bin/true".as_ref(),
                "-thin".as_ref(),
                "arm64e".as_ref(),
                "-output".as_ref(),
                f.as_os_str(),
            ],
        );
        assert!(thin.is_some_and(|(ok, _)| ok) && is_macho64(&f));
        let not_macho = d.join("n");
        std::fs::write(&not_macho, b"#!/bin/sh\n").unwrap();
        assert!(!sign(&not_macho, "ai.vmmate.dev.test"));
        if wanted() && identity_hash().is_some() {
            assert!(sign(&f, "ai.vmmate.dev.test"));
            assert_eq!(
                crate::policy::file_signing_identifier(&f).as_deref(),
                Some("ai.vmmate.dev.test")
            );
            // hardened runtime, the release entitlements, no entitlement file left behind
            let (_, ents) = run(
                Path::new("/usr/bin/codesign"),
                &[
                    "-d".as_ref(),
                    "--entitlements".as_ref(),
                    "-".as_ref(),
                    "--xml".as_ref(),
                    f.as_os_str(),
                ],
            )
            .unwrap();
            assert!(ents.contains("com.apple.security.cs.allow-dyld-environment-variables"));
            let (ok, _) = run(
                Path::new("/bin/sh"),
                &[
                    "-c".as_ref(),
                    "/usr/bin/codesign -dvv \"$0\" 2>&1 | grep '^CodeDirectory .*flags=' | grep runtime | grep -q library-validation"
                        .as_ref(),
                    f.as_os_str(),
                ],
            )
            .unwrap();
            assert!(
                ok,
                "the copy carries the hardened runtime and library validation"
            );
            let left: Vec<_> = std::fs::read_dir(&d)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".devsign-"))
                .collect();
            assert!(left.is_empty());
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
