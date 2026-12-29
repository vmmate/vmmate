//! What vmmate-volumes (main.rs) accepts and passes on, apart from the macOS-only process work
//! so it is tested on every host.
//!
//! The person's Removable Volumes grant belongs to the helper, and any process of the same user
//! can start it. So it runs exactly one shape of command, the one the controller builds
//! (policy.rs `ConfinedSpawner::command_with_fd3`): `/usr/bin/sandbox-exec -p <profile>
//! <absolute program> [args...]`. Every other program or argument shape is refused before
//! anything starts, and the environment it passes on carries no dynamic-linker variable that
//! could load or interpose code in what it starts.

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;

/// The one program the helper execs (a platform binary: it keeps the helper's TCC attribution
/// and applies the profile before it execs the confined program).
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Exit status when the helper refuses to start anything.
pub const REFUSED: i32 = 126;

pub const USAGE: &str =
    "usage: vmmate-volumes /usr/bin/sandbox-exec -p <profile> <absolute program> [args...]";

/// Whether `args` (the helper's own arguments, its name excluded) are a command it runs: the
/// sandbox-exec path exactly, its profile inline (`-p`, never a file another process could
/// swap), and an absolute program right after it, so sandbox-exec takes no further option
/// (`-D`, `-f`, a second `-p`) from the arguments.
pub fn check_argv(args: &[OsString]) -> Result<(), &'static str> {
    let [exe, flag, profile, program, ..] = args else {
        return Err(USAGE);
    };
    if exe.as_bytes() != SANDBOX_EXEC.as_bytes() {
        return Err("it runs /usr/bin/sandbox-exec only");
    }
    if flag.as_bytes() != b"-p" {
        return Err("sandbox-exec must get its profile inline (-p)");
    }
    if profile.is_empty() {
        return Err("the sandbox profile is empty");
    }
    if !program.as_bytes().starts_with(b"/") {
        return Err("the confined program must be an absolute path");
    }
    if args.iter().any(|a| a.as_bytes().contains(&0)) {
        return Err("an argument holds a NUL byte");
    }
    Ok(())
}

/// A variable the dynamic linker reads to load or interpose code: `DYLD_*`, `LD_*` (the
/// ELF spelling some tools still honour), and the `__XPC_` forms launchd turns into them for
/// an XPC service.
pub fn loader_var(name: &[u8]) -> bool {
    let name = name.strip_prefix(b"__XPC_").unwrap_or(name);
    name.starts_with(b"DYLD_") || name.starts_with(b"LD_")
}

/// `vars` as the `NAME=value` entries of an exec's environment, without any [`loader_var`]
/// (and without a name that is empty or holds `=`, or an entry with a NUL).
pub fn scrubbed_env(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Vec<CString> {
    vars.into_iter()
        .filter(|(k, _)| {
            let k = k.as_bytes();
            !k.is_empty() && !k.contains(&b'=') && !loader_var(k)
        })
        .filter_map(|(k, v)| {
            let mut e = k.as_bytes().to_vec();
            e.push(b'=');
            e.extend_from_slice(v.as_bytes());
            CString::new(e).ok()
        })
        .collect()
}

/// The code requirement a developer build's parent must satisfy:
/// the controller signed by scripts/dev-sign.sh with the vmmate-dev identity. Its copies (the
/// environment host and leader copies in VMMATE_HOME/libexec) carry the same signature.
pub const DEV_PARENT_REQUIREMENT: &str = r#"identifier "ai.vmmate.dev.vmmate" and certificate leaf = H"632cbc277adde171ce06636f77b3b5e924c706d5""#;

/// The requirement compiled into this helper for its parent: a release build sets
/// `VMMATE_XVOL_PARENT_REQUIREMENT` (scripts/package.sh: the team's Developer ID and the
/// controller's `<bundle id>.vmmate` identifier); any other build uses [`DEV_PARENT_REQUIREMENT`].
pub const PARENT_REQUIREMENT: &str = match option_env!("VMMATE_XVOL_PARENT_REQUIREMENT") {
    Some(r) => r,
    None => DEV_PARENT_REQUIREMENT,
};

/// The verdict on `check`, what `sandbox_check(getpid(), NULL, 0)` returned (libsystem_sandbox,
/// SANDBOX_FILTER_NONE: 0 under no sandbox profile, 1 under one, -1 when it cannot tell).
/// The helper runs only unsandboxed: its parent check names the
/// controller image that forked the process, and an exec chain below a controller fork keeps
/// that, so a confined guest (spawned disclaimed from a controller fork) that execs the helper
/// would pass it and carry the person's Removable Volumes grant into its own tree. A sandbox
/// survives every exec and fork, so such a guest is always sandboxed here; the controller never
/// is (it runs sandbox-exec itself). Anything but a clear "no" refuses (fail closed).
pub fn sandbox_verdict(check: i32) -> Result<(), &'static str> {
    match check {
        0 => Ok(()),
        c if c > 0 => Err(
            "it runs inside a sandbox (a confined program cannot start it; the controller starts it unsandboxed)",
        ),
        _ => Err("whether it runs inside a sandbox cannot be read"),
    }
}

/// Bits of a process's kernel code-signing status (xnu `osfmk/kern/cs_blobs.h`,
/// `csops(CS_OPS_STATUS)`).
pub const CS_VALID: u32 = 0x1;
/// The CodeDirectory flag of an ad-hoc signature, cargo's linker signature included (its
/// CodeDirectory flags are 0x20002). Read it from the signature (`kSecCodeInfoFlags`): macOS 27's
/// kernel status never carries it, ad-hoc or linker-signed alike (measured 2026-11-10:
/// 0x22020201 and 0x22000201).
pub const CS_ADHOC: u32 = 0x2;
pub const CS_GET_TASK_ALLOW: u32 = 0x4;
pub const CS_REQUIRE_LV: u32 = 0x2000;
pub const CS_RUNTIME: u32 = 0x1_0000;
pub const CS_DEBUGGED: u32 = 0x1000_0000;

/// Whether a helper whose running image has the CodeDirectory flags `own` checks its parent:
/// always in a release profile; in a debug profile (cargo's own builds, the tests) only when it
/// is not ad-hoc or linker-signed (an ad-hoc release build could hold
/// a grant a person clicked Allow for, since TCC pins ad-hoc code by its cdhash). A Developer ID
/// or vmmate-dev signature never has the ad-hoc flag. Unreadable flags check (fail closed).
/// `forced` ([`CHECK_PARENT_ENV`] set) makes an ad-hoc debug helper check too, so the tests run
/// the real check on cargo's build; it can only add the check, never skip it.
pub fn checks_parent(own: Option<u32>, forced: bool) -> bool {
    checks_parent_in(cfg!(debug_assertions), own, forced)
}

/// [`checks_parent`] for a build with (`debug`) or without debug assertions.
pub fn checks_parent_in(debug: bool, own: Option<u32>, forced: bool) -> bool {
    forced || !(debug && own.is_some_and(|s| s & CS_ADHOC != 0))
}

/// Set (to anything), an ad-hoc debug helper checks its parent as a signed one does (tests only;
/// a no-op for every other helper, which always checks).
pub const CHECK_PARENT_ENV: &str = "VMMATE_XVOL_CHECK_PARENT";

/// A process's identity record (xnu `bsd/sys/proc_info_private.h`,
/// `proc_pidinfo(PROC_PIDUNIQIDENTIFIERINFO)`, 56 bytes, API). `orig_ppidversion` is the
/// pid version its parent had when it forked this process (xnu `kern_fork.c`, macOS 15.4+;
/// reserved, 0, before): an exec of the parent gives the parent a new pid version
/// (`kern_exec.c`), so the pair (parent pid, `orig_ppidversion`) names the parent image that
/// started the helper, never one the parent exec'd afterwards.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UniqIdentifierInfo {
    pub uuid: [u8; 16],
    pub uniqueid: u64,
    pub puniqueid: u64,
    pub idversion: i32,
    pub orig_ppidversion: i32,
    pub reserve2: u64,
    pub reserve3: u64,
}

/// `proc_pidinfo` flavor of [`UniqIdentifierInfo`].
pub const PROC_PIDUNIQIDENTIFIERINFO: i32 = 17;

/// The audit token of the process `pid` at pid version `pidversion`: `audit_token_t.val` is
/// auid, euid, egid, ruid, rgid, pid, asid, pidversion (xnu `bsm/audit.h`). The kernel's
/// `csops_audittoken` and the Security framework's `kSecGuestAttributeAudit` lookup
/// (libsecurity_codesigning cskernel.cpp, csprocess.cpp) go by val[5] and val[7] and fail
/// with ESRCH / errSecCSNoSuchCode once the process at that pid runs another image. The other
/// fields are taken from `own`, the helper's own token (its parent runs as the same user).
pub fn audit_token(own: [u32; 8], pid: i32, pidversion: i32) -> [u32; 8] {
    let mut t = own;
    t[5] = pid as u32;
    t[7] = pidversion as u32;
    t
}

/// The verdict on the helper's parent: `ppid` read first;
/// `version`, the parent's pid version when it started the helper ([`UniqIdentifierInfo`]);
/// whether the parent's audit token at that version satisfies [`PARENT_REQUIREMENT`]
/// (`signed_as_required`, false once the parent exec'd); its kernel code-signing `status`
/// read by the same token: valid, hardened runtime and library validation (so no code that
/// is not signed like it loads, `DYLD_INSERT_LIBRARIES` included), neither debuggable
/// (`get-task-allow`: any same-user process could take it over through task_for_pid) nor
/// debugged; then `ppid_after`, read last. While the helper lives its parent's pid cannot be
/// reused (the parent would have to exit first, and then the helper is reparented to launchd).
pub fn parent_verdict(
    ppid: i32,
    version: Option<i32>,
    signed_as_required: bool,
    status: Option<u32>,
    ppid_after: i32,
) -> Result<(), &'static str> {
    if ppid <= 1 {
        return Err("it has no parent process (start it from the VMMate controller)");
    }
    if !version.is_some_and(|v| v != 0) {
        return Err(
            "the parent's pid version at its start is unknown (macOS 15.4 or later is needed)",
        );
    }
    if !signed_as_required {
        return Err(
            "its parent is not the VMMate controller (code requirement not met, or it exec'd)",
        );
    }
    let Some(s) = status else {
        return Err("its parent's code-signing status cannot be read (or it exec'd)");
    };
    if s & (CS_GET_TASK_ALLOW | CS_DEBUGGED) != 0 {
        return Err(
            "its parent is debuggable or was debugged (get-task-allow: scripts/dev-sign.sh --debuggable); the external-volume route needs the default signing",
        );
    }
    let need = CS_VALID | CS_RUNTIME | CS_REQUIRE_LV;
    if s & need != need {
        return Err(
            "its parent does not run with a valid signature, the hardened runtime and library validation",
        );
    }
    if ppid_after != ppid {
        return Err("its parent exited while it was checked");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parent_must_be_the_signed_controller_with_runtime_and_library_validation_and_stay() {
        let ok = CS_VALID | CS_RUNTIME | CS_REQUIRE_LV;
        let v = Some(4711);
        assert_eq!(parent_verdict(500, v, true, Some(ok), 500), Ok(()));
        assert_eq!(parent_verdict(500, v, true, Some(ok | 0x300), 500), Ok(()));
        for (ppid, version, signed, status, after) in [
            (1, v, true, Some(ok), 1),
            (0, v, true, Some(ok), 0),
            // the parent's version at the helper's start unknown (before macOS 15.4)
            (500, None, true, Some(ok), 500),
            (500, Some(0), true, Some(ok), 500),
            // not the controller, or the token no longer names a running image (it exec'd)
            (500, v, false, Some(ok), 500),
            (500, v, true, None, 500),
            (500, v, true, Some(CS_VALID), 500),
            (500, v, true, Some(CS_RUNTIME | CS_REQUIRE_LV), 500),
            // Library validation required, debuggable or debugged refused
            (500, v, true, Some(CS_VALID | CS_RUNTIME), 500),
            (500, v, true, Some(ok | CS_GET_TASK_ALLOW), 500),
            (500, v, true, Some(ok | CS_DEBUGGED), 500),
            (500, v, true, Some(ok), 1),
            (500, v, true, Some(ok), 501),
        ] {
            assert!(
                parent_verdict(ppid, version, signed, status, after).is_err(),
                "{ppid} {version:?} {signed} {status:?} {after}"
            );
        }
    }

    #[test]
    fn runs_only_outside_any_sandbox() {
        assert_eq!(sandbox_verdict(0), Ok(()));
        for c in [1, 2, -1, i32::MIN, i32::MAX] {
            assert!(sandbox_verdict(c).is_err(), "{c}");
        }
        assert!(sandbox_verdict(1).unwrap_err().contains("inside a sandbox"));
    }

    #[test]
    fn a_debuggable_parent_is_told_how_to_sign() {
        let s = CS_VALID | CS_RUNTIME | CS_REQUIRE_LV | CS_GET_TASK_ALLOW;
        let why = parent_verdict(500, Some(9), true, Some(s), 500).unwrap_err();
        assert!(why.contains("--debuggable"), "{why}");
    }

    #[test]
    fn only_an_ad_hoc_debug_helper_skips_the_parent_check() {
        // CodeDirectory flags as codesign -dv prints them: a certificate signature with the
        // hardened runtime (Developer ID, vmmate-dev), none, ad-hoc, cargo's linker signature
        assert!(checks_parent_in(true, None, false));
        assert!(checks_parent_in(true, Some(CS_RUNTIME), false));
        assert!(checks_parent_in(true, Some(0), false));
        assert!(!checks_parent_in(true, Some(CS_ADHOC), false));
        assert!(!checks_parent_in(true, Some(0x2_0002), false));
        // why the flags come from the signature: the kernel's status of a linker-signed process
        // on macOS 27 has no CS_ADHOC, so it reads as "not ad-hoc"
        assert!(checks_parent_in(true, Some(0x2202_0201), false));
        // A release-profile helper checks, ad-hoc or not
        assert!(checks_parent_in(false, None, false));
        assert!(checks_parent_in(false, Some(CS_ADHOC), false));
        assert!(checks_parent_in(false, Some(0x2_0002), false));
        assert!(checks_parent_in(false, Some(CS_RUNTIME), false));
        assert_eq!(
            checks_parent(Some(CS_ADHOC), false),
            !cfg!(debug_assertions)
        );
        // forcing only ever adds the check
        for debug in [true, false] {
            for own in [
                None,
                Some(0),
                Some(CS_ADHOC),
                Some(0x2_0002),
                Some(CS_RUNTIME),
            ] {
                assert!(checks_parent_in(debug, own, true), "{debug} {own:?}");
            }
        }
    }

    #[test]
    fn the_identity_record_has_the_kernels_layout() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<UniqIdentifierInfo>(), 56);
        assert_eq!(offset_of!(UniqIdentifierInfo, uniqueid), 16);
        assert_eq!(offset_of!(UniqIdentifierInfo, puniqueid), 24);
        assert_eq!(offset_of!(UniqIdentifierInfo, idversion), 32);
        assert_eq!(offset_of!(UniqIdentifierInfo, orig_ppidversion), 36);
        assert_eq!(offset_of!(UniqIdentifierInfo, reserve2), 40);
    }

    #[test]
    fn the_audit_token_names_the_pid_and_its_version() {
        let own = [501, 501, 20, 501, 20, 900, 100_003, 31];
        assert_eq!(
            audit_token(own, 4242, 777),
            [501, 501, 20, 501, 20, 4242, 100_003, 777]
        );
    }

    #[test]
    fn the_dev_parent_requirement_names_the_controller_and_the_dev_identity() {
        assert!(DEV_PARENT_REQUIREMENT.starts_with(r#"identifier "ai.vmmate.dev.vmmate" and "#));
        assert!(
            DEV_PARENT_REQUIREMENT
                .ends_with(r#"certificate leaf = H"632cbc277adde171ce06636f77b3b5e924c706d5""#)
        );
        if option_env!("VMMATE_XVOL_PARENT_REQUIREMENT").is_none() {
            assert_eq!(PARENT_REQUIREMENT, DEV_PARENT_REQUIREMENT);
        }
    }

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    const PROFILE: &str = "(version 1)(deny default)";

    #[test]
    fn runs_only_sandbox_exec_with_an_inline_profile_and_an_absolute_program() {
        check_argv(&args(&[SANDBOX_EXEC, "-p", PROFILE, "/x/wine", "a", "-D"])).unwrap();
        check_argv(&args(&[SANDBOX_EXEC, "-p", PROFILE, "/x/wine"])).unwrap();
    }

    #[test]
    fn refuses_any_other_program() {
        for a in [
            &["/bin/sh", "-c", "cp -R /Volumes/X9/a /tmp/b"][..],
            &["/bin/sh", "-p", PROFILE, "/x"],
            &["sandbox-exec", "-p", PROFILE, "/x"],
            &["/usr/bin/../bin/sandbox-exec", "-p", PROFILE, "/x"],
            &["//usr/bin/sandbox-exec", "-p", PROFILE, "/x"],
            &["/usr/bin/sandbox-exec ", "-p", PROFILE, "/x"],
            &["/usr/local/bin/sandbox-exec", "-p", PROFILE, "/x"],
            &["/x/wine", "-p", PROFILE, "/x"],
        ] {
            assert!(check_argv(&args(a)).is_err(), "{a:?}");
        }
    }

    #[test]
    fn refuses_other_argument_shapes() {
        for a in [
            &[][..],
            &[SANDBOX_EXEC],
            &[SANDBOX_EXEC, "-p", PROFILE],
            &[SANDBOX_EXEC, "/bin/sh"],
            &[SANDBOX_EXEC, "-f", "/tmp/profile.sb", "/bin/sh"],
            &[SANDBOX_EXEC, "-n", "no-network", "/bin/sh"],
            &[SANDBOX_EXEC, "-D", "A=1", "-p", PROFILE, "/bin/sh"],
            &[SANDBOX_EXEC, "-p", "", "/bin/sh"],
            // a relative program, or an option where the program goes
            &[SANDBOX_EXEC, "-p", PROFILE, "sh"],
            &[SANDBOX_EXEC, "-p", PROFILE, "./sh"],
            &[SANDBOX_EXEC, "-p", PROFILE, "-D", "A=1", "/bin/sh"],
            &[
                SANDBOX_EXEC,
                "-p",
                PROFILE,
                "-p",
                "(version 1)(allow default)",
                "/bin/sh",
            ],
            &[SANDBOX_EXEC, "-p", PROFILE, "--", "/bin/sh"],
            &[SANDBOX_EXEC, "-p", PROFILE, ""],
        ] {
            assert!(check_argv(&args(a)).is_err(), "{a:?}");
        }
        let nul = vec![
            OsString::from(SANDBOX_EXEC),
            "-p".into(),
            PROFILE.into(),
            "/bin/sh".into(),
            OsString::from("a\0b"),
        ];
        assert!(check_argv(&nul).is_err());
    }

    #[test]
    fn loader_variables_are_removed_and_the_rest_kept() {
        let vars = [
            ("DYLD_INSERT_LIBRARIES", "/tmp/evil.dylib"),
            ("DYLD_LIBRARY_PATH", "/tmp"),
            ("DYLD_FRAMEWORK_PATH", "/tmp"),
            ("DYLD_FALLBACK_LIBRARY_PATH", "/tmp"),
            ("DYLD_IMAGE_SUFFIX", "_debug"),
            ("DYLD_FORCE_FLAT_NAMESPACE", "1"),
            ("__XPC_DYLD_INSERT_LIBRARIES", "/tmp/evil.dylib"),
            ("LD_PRELOAD", "/tmp/evil.so"),
            ("LD_LIBRARY_PATH", "/tmp"),
            ("__XPC_LD_PRELOAD", "/tmp/evil.so"),
            ("HOME", "/Users/o"),
            ("WINEPREFIX", "/Volumes/X9/vmmate/prefixes/e1"),
            ("VMMATE_GPU", "106b:1"),
            ("MY_DYLD_NOTE", "kept: not a loader variable"),
            ("", "nameless"),
        ];
        let env = scrubbed_env(vars.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        let env: Vec<&str> = env.iter().map(|c| c.to_str().unwrap()).collect();
        assert_eq!(
            env,
            [
                "HOME=/Users/o",
                "WINEPREFIX=/Volumes/X9/vmmate/prefixes/e1",
                "VMMATE_GPU=106b:1",
                "MY_DYLD_NOTE=kept: not a loader variable",
            ]
        );
        for k in ["DYLD_", "LD_", "__XPC_DYLD_X"] {
            assert!(loader_var(k.as_bytes()), "{k}");
        }
        for k in ["dyld_x", "OLD_X", "__XPC_HOME"] {
            assert!(!loader_var(k.as_bytes()), "{k}");
        }
    }
}
