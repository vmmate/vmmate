//! The second, independent check on an update: the unpacked app must be signed by vmmate's
//! Developer ID team, notarized (ticket stapled), with the hardened runtime, and every nested
//! piece of code and every resource must match the seal. Done with the Security framework's
//! static code validation (what `codesign --verify --deep --strict -R` does).
//!
//! An app the updater installs is not quarantined (curl sets no quarantine flag), so
//! Gatekeeper will not look at it when it starts: this check is the gate. It is strict on
//! purpose and is run twice: on the unpacked copy before anything is stopped, and on the
//! installed copy right after the swap (what is at the app's path is what was checked).

use std::path::Path;

pub use crate::policy::{Policy, developer_id_requirement};
use crate::sys::{self, Cf};

/// `kSecCSCheckAllArchitectures`
const CHECK_ALL_ARCHITECTURES: u32 = 1 << 0;
/// `kSecCSCheckNestedCode`
const CHECK_NESTED_CODE: u32 = 1 << 3;
/// `kSecCSStrictValidate`
const STRICT_VALIDATE: u32 = 1 << 4;
/// `kSecCSRestrictSymlinks`: no symbolic link in the bundle may point outside it.
const RESTRICT_SYMLINKS: u32 = 1 << 7;
/// `kSecCSRestrictToAppLike`
const RESTRICT_TO_APP_LIKE: u32 = 1 << 8;
/// `kSecCSRestrictSidebandData`: no signature data in extended attributes (the extractor
/// drops them).
const RESTRICT_SIDEBAND_DATA: u32 = 1 << 9;
/// `kSecCSNoNetworkAccess`
const NO_NETWORK_ACCESS: u32 = 1 << 29;
/// `kSecCSSigningInformation`
const SIGNING_INFORMATION: u32 = 1 << 1;
/// `kSecCodeSignatureRuntime` in the code directory flags.
const RUNTIME_FLAG: u32 = 0x1_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signed {
    pub identifier: String,
    pub team_id: Option<String>,
    pub flags: u32,
}

fn check_names(p: &Policy) -> Result<(), String> {
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    };
    if !ok(&p.identifier) || !(p.team_id.is_empty() || ok(&p.team_id)) {
        return Err("bad identifier or team in the signing policy".into());
    }
    if p.team_id.is_empty() && p.developer_id {
        return Err("a Developer ID policy needs a team".into());
    }
    Ok(())
}

/// Validate the bundle at `app` against `policy`.
pub fn verify(app: &Path, policy: &Policy) -> Result<Signed, String> {
    check_names(policy)?;
    let code = static_code(app, true)?;
    let req = requirement(&policy.requirement())?;
    let mut flags = CHECK_ALL_ARCHITECTURES
        | CHECK_NESTED_CODE
        | STRICT_VALIDATE
        | RESTRICT_SYMLINKS
        | RESTRICT_TO_APP_LIKE
        | RESTRICT_SIDEBAND_DATA;
    if !policy.network {
        flags |= NO_NETWORK_ACCESS;
    }
    let mut err = std::ptr::null();
    // SAFETY: code and req are valid; err is a valid out-pointer.
    let st = unsafe { sys::SecStaticCodeCheckValidityWithErrors(code.0, flags, req.0, &mut err) };
    if st != 0 {
        let why = if err.is_null() {
            String::new()
        } else {
            sys::cf_error_text(err)
        };
        return Err(format!(
            "the code signature check failed: {} (OSStatus {st}{})",
            status_text(st),
            if why.is_empty() || why.contains("couldn’t be completed") {
                String::new()
            } else {
                format!(", {why}")
            }
        ));
    }
    if !err.is_null() {
        drop(Cf(err));
    }
    let (cs_flags, team, ident, _) = signing_info(code.0)?;
    if policy.hardened_runtime && cs_flags & RUNTIME_FLAG == 0 {
        return Err("the app is not signed with the hardened runtime".into());
    }
    if !policy.team_id.is_empty() && team.as_deref() != Some(policy.team_id.as_str()) {
        return Err(format!(
            "the app is signed by team {}, not {}",
            team.as_deref().unwrap_or("(none)"),
            policy.team_id
        ));
    }
    let identifier = ident.unwrap_or_default();
    if identifier != policy.identifier {
        return Err(format!("the app's identifier is {identifier}"));
    }
    Ok(Signed {
        identifier,
        team_id: team,
        flags: cs_flags,
    })
}

/// `kSecCSDoNotValidateResources`
const DO_NOT_VALIDATE_RESOURCES: u32 = 1 << 2;
/// `errSecCSUnsigned`
const ERR_UNSIGNED: i32 = -67062;
/// `errSecCSReqFailed`
const ERR_REQ_FAILED: i32 = -67050;

/// Code signing flags, team, identifier and cdhash, as a signature declares them.
type SigningInfo = (u32, Option<String>, Option<String>, Option<Vec<u8>>);

/// Signing flags, team, identifier and cdhash of a static or running code object (no
/// validation: the caller validates first, or wants only what the signature says).
fn signing_info(code: sys::SecStaticCodeRef) -> Result<SigningInfo, String> {
    let mut info = std::ptr::null();
    // SAFETY: code is a valid code object; info is a valid out-pointer.
    let st = unsafe { sys::SecCodeCopySigningInformation(code, SIGNING_INFORMATION, &mut info) };
    let info = Cf::new(info)
        .filter(|_| st == 0)
        .ok_or_else(|| format!("no signing information (OSStatus {st})"))?;
    // SAFETY: info is a CFDictionary; the keys are framework statics; values are borrowed and
    // copied out before info is released.
    unsafe {
        Ok((
            sys::cf_to_u32(sys::CFDictionaryGetValue(info.0, sys::kSecCodeInfoFlags)).unwrap_or(0),
            sys::cf_to_string(sys::CFDictionaryGetValue(
                info.0,
                sys::kSecCodeInfoTeamIdentifier,
            )),
            sys::cf_to_string(sys::CFDictionaryGetValue(
                info.0,
                sys::kSecCodeInfoIdentifier,
            )),
            sys::cf_to_data(sys::CFDictionaryGetValue(info.0, sys::kSecCodeInfoUnique)),
        ))
    }
}

/// A requirement object from its text.
fn requirement(text: &str) -> Result<Cf, String> {
    let text = Cf::string(text).ok_or("requirement text")?;
    let mut req = std::ptr::null();
    // SAFETY: text is a valid CFString; req is a valid out-pointer.
    let st = unsafe { sys::SecRequirementCreateWithString(text.0, 0, &mut req) };
    Cf::new(req)
        .filter(|_| st == 0)
        .ok_or_else(|| format!("bad code requirement (OSStatus {st})"))
}

/// The static code object of the file or bundle at `path`.
fn static_code(path: &Path, is_dir: bool) -> Result<Cf, String> {
    let url = Cf::url(path, is_dir).ok_or("bad path")?;
    let mut code = std::ptr::null();
    // SAFETY: url is a valid CFURL; code is a valid out-pointer.
    let st = unsafe { sys::SecStaticCodeCreateWithPath(url.0, 0, &mut code) };
    Cf::new(code)
        .filter(|_| st == 0)
        .ok_or_else(|| format!("{} is not signed code (OSStatus {st})", path.display()))
}

fn plain_name(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// What a helper executable the controller ships must satisfy: Developer ID, signed by
/// `team` (the controller's own team, read from the running image by the caller, never a
/// constant), and, when given, with exactly that signing identifier (one helper cannot pass as
/// another). Both go into requirement text, so they must be plain names.
pub fn helper_requirement(team: &str, identifier: Option<&str>) -> Result<String, String> {
    if !plain_name(team, 32) || team.contains(['.', '-']) {
        return Err(format!("{team:?} is not a team identifier"));
    }
    let mut r = String::new();
    if let Some(id) = identifier {
        if !plain_name(id, 255) {
            return Err(format!("{id:?} is not a signing identifier"));
        }
        r.push_str(&format!("identifier \"{id}\" and "));
    }
    r.push_str(&format!(
        "{} and certificate leaf[subject.OU] = \"{team}\"",
        developer_id_requirement()
    ));
    Ok(r)
}

/// How the running process itself is signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfSigning {
    /// Developer ID signed by this team, with this signing identifier.
    DeveloperId { team: String, identifier: String },
    /// The running image has no team (ad-hoc, unsigned): a developer build.
    NotDeveloperId(String),
    /// Anything else (a team but not a Developer ID, the file on disk is not the running image,
    /// the Security framework could not say): callers fail closed.
    Unknown(String),
}

/// `CS_OPS_STATUS`, `CS_OPS_CDHASH`, `CS_OPS_TEAMID` (xnu `sys/codesign.h`).
const CS_OPS_STATUS: u32 = 0;
const CS_OPS_CDHASH: u32 = 5;
const CS_OPS_TEAMID: u32 = 14;
/// `CS_VALID` in the kernel's code signing status of a process.
const CS_VALID: u32 = 0x1;

/// The kernel's record of this process's image: code signing status, cdhash, team.
fn kernel_self() -> Result<(u32, [u8; 20], Option<String>), String> {
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() };
    let mut status: u32 = 0;
    // SAFETY: status is a writable u32 of the size passed.
    if unsafe { sys::csops(pid, CS_OPS_STATUS, (&mut status as *mut u32).cast(), 4) } != 0 {
        return Err(format!("csops status: {}", std::io::Error::last_os_error()));
    }
    let mut cdhash = [0u8; 20];
    // SAFETY: cdhash is a writable buffer of the size passed.
    if unsafe { sys::csops(pid, CS_OPS_CDHASH, cdhash.as_mut_ptr().cast(), 20) } != 0 {
        return Err(format!("csops cdhash: {}", std::io::Error::last_os_error()));
    }
    // a blob: big-endian magic and length, then the NUL-terminated team; ENOENT for none
    let mut blob = [0u8; 8 + 64];
    // SAFETY: blob is a writable buffer of the size passed; it is zeroed, so the string the
    // kernel copies in is NUL-terminated within it.
    let r = unsafe { sys::csops(pid, CS_OPS_TEAMID, blob.as_mut_ptr().cast(), blob.len() - 1) };
    let team = if r == 0 {
        let t = &blob[8..];
        let end = t.iter().position(|&b| b == 0).unwrap_or(t.len());
        Some(String::from_utf8_lossy(&t[..end]).into_owned()).filter(|t| !t.is_empty())
    } else {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOENT) {
            return Err(format!("csops team: {e}"));
        }
        None
    };
    Ok((status, cdhash, team))
}

/// Check this process against the requirement `text`: the kernel still holds its signature
/// valid (`CS_VALID`), the code on disk is the running image (the same cdhash as the kernel's:
/// a binary replaced while running fails), and that code satisfies `text`, executable pages and
/// Info.plist binding checked, the bundle's resource seal not (`kSecCSDoNotValidateResources`:
/// for the controller that seal is the whole app, engine included, seconds of hashing). The
/// OSStatus of the requirement check (0 when satisfied) and the on-disk code's signing
/// identifier, or an error text.
fn check_self(text: &str) -> Result<(i32, Option<String>), String> {
    let (status, kernel_cdhash, _) = kernel_self()?;
    if status & CS_VALID == 0 {
        return Err("the kernel no longer holds this process's signature valid".into());
    }
    let mut code = std::ptr::null();
    // SAFETY: code is a valid out-pointer.
    let st = unsafe { sys::SecCodeCopySelf(0, &mut code) };
    let code = Cf::new(code)
        .filter(|_| st == 0)
        .ok_or_else(|| format!("SecCodeCopySelf failed (OSStatus {st})"))?;
    let mut on_disk = std::ptr::null();
    // SAFETY: code is a valid code object; on_disk is a valid out-pointer.
    let st = unsafe { sys::SecCodeCopyStaticCode(code.0, 0, &mut on_disk) };
    let on_disk = Cf::new(on_disk)
        .filter(|_| st == 0)
        .ok_or_else(|| format!("no static code of this process (OSStatus {st})"))?;
    let (_, _, identifier, disk_cdhash) = signing_info(on_disk.0)?;
    if disk_cdhash.as_deref() != Some(&kernel_cdhash[..]) {
        return Err(
            "the program file on disk is not the running image (replaced while running?)".into(),
        );
    }
    let req = requirement(text)?;
    let mut err = std::ptr::null();
    // SAFETY: on_disk and req are valid; err is a valid out-pointer.
    let st = unsafe {
        sys::SecStaticCodeCheckValidityWithErrors(
            on_disk.0,
            DO_NOT_VALIDATE_RESOURCES | NO_NETWORK_ACCESS,
            req.0,
            &mut err,
        )
    };
    drop(Cf::new(err));
    Ok((st, identifier))
}

/// The kernel's record of the running image, taken once at startup (three csops calls, no
/// Security framework work): [`self_signing_pinned`] later checks the on-disk code against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSelf {
    cdhash: [u8; 20],
    team: Option<String>,
}

/// This process's [`KernelSelf`] now (microseconds: no page hashing).
pub fn kernel_snapshot() -> Result<KernelSelf, String> {
    kernel_self().map(|(_, cdhash, team)| KernelSelf { cdhash, team })
}

/// How this process is signed, from the kernel's record of the running image (csops), never
/// from the file alone: a binary swapped on disk under a running Developer ID controller makes
/// it Unknown, not a developer build. Neither the keychain nor the network is used.
pub fn self_signing() -> SelfSigning {
    self_signing_pinned(&kernel_snapshot())
}

/// [`self_signing`] against a snapshot taken earlier (at startup): the kernel's cdhash must
/// still be the snapshot's and the on-disk code must have it, so a file swapped between the
/// snapshot and this check is Unknown. The static check hashes the program's pages (tens of
/// ms for the controller), so callers run it on first need, not on every start.
///
/// A team whose leaf certificate is Apple-issued for that team but not Developer ID (Apple
/// Development, Mac App Store) is NotDeveloperId: a developer build like an ad-hoc one.
pub fn self_signing_pinned(snap: &Result<KernelSelf, String>) -> SelfSigning {
    let snap = match snap {
        Ok(s) => s,
        Err(e) => return SelfSigning::Unknown(e.clone()),
    };
    let Some(team) = snap.team.clone() else {
        return SelfSigning::NotDeveloperId(
            "the running image has no team (ad-hoc or unsigned)".into(),
        );
    };
    match kernel_self() {
        Ok((_, now, _)) if now == snap.cdhash => {}
        Ok(_) => return SelfSigning::Unknown("the kernel's cdhash of this process changed".into()),
        Err(e) => return SelfSigning::Unknown(e),
    }
    // the team the code directory names must be the leaf certificate's too
    let req = match helper_requirement(&team, None) {
        Ok(r) => r,
        Err(e) => return SelfSigning::Unknown(e),
    };
    match check_self(&req) {
        Ok((0, Some(identifier))) if plain_name(&identifier, 255) => {
            SelfSigning::DeveloperId { team, identifier }
        }
        Ok((0, id)) => SelfSigning::Unknown(format!("own signing identifier {id:?}")),
        Ok((ERR_REQ_FAILED, _))
            if check_self(&format!(
                "anchor apple generic and certificate leaf[subject.OU] = \"{team}\""
            ))
            .is_ok_and(|r| r.0 == 0) =>
        {
            SelfSigning::NotDeveloperId(format!(
                "team {team}, an Apple-issued signature that is not Developer ID (Apple Development?)"
            ))
        }
        Ok((st, _)) => SelfSigning::Unknown(format!(
            "team {team}, but the own signature check failed: {} (OSStatus {st})",
            status_text(st)
        )),
        Err(e) => SelfSigning::Unknown(e),
    }
}

/// Validate the executable at `path` as a helper of `team` with signing identifier
/// `identifier` (helper_requirement): every architecture, strict, no network, the hardened
/// runtime. Its executable pages and signature are checked, a bundle's resource seal is not
/// (`kSecCSDoNotValidateResources`: the controller's own bundle seal covers the whole engine).
/// The main executable of a signed bundle is still checked against that bundle's Info.plist
/// binding.
pub fn verify_helper(path: &Path, team: &str, identifier: Option<&str>) -> Result<Signed, String> {
    verify_executable(path, &helper_requirement(team, identifier)?)
}

/// Validate the executable at `path` against the code requirement `requirement_text`, as
/// [`verify_helper`] does for a team's helper: every architecture, strict, no network, the
/// hardened runtime. For a program whose identity is pinned by a requirement of its own (the
/// development-signed external-volume helper, XV1: `identifier ... and certificate leaf = H"..."`,
/// which no ad-hoc or linker signature satisfies).
pub fn verify_executable(path: &Path, requirement_text: &str) -> Result<Signed, String> {
    let req = requirement(requirement_text)?;
    let code = static_code(path, false)?;
    let mut err = std::ptr::null();
    // SAFETY: code and req are valid; err is a valid out-pointer.
    let st = unsafe {
        sys::SecStaticCodeCheckValidityWithErrors(
            code.0,
            CHECK_ALL_ARCHITECTURES
                | STRICT_VALIDATE
                | DO_NOT_VALIDATE_RESOURCES
                | RESTRICT_SIDEBAND_DATA
                | NO_NETWORK_ACCESS,
            req.0,
            &mut err,
        )
    };
    let why = if err.is_null() {
        String::new()
    } else {
        sys::cf_error_text(err)
    };
    if st != 0 {
        return Err(format!(
            "{}: {} (OSStatus {st}{})",
            path.display(),
            helper_status_text(st),
            if why.is_empty() {
                String::new()
            } else {
                format!(", {why}")
            }
        ));
    }
    let (flags, team_got, ident, _) = signing_info(code.0)?;
    if flags & RUNTIME_FLAG == 0 {
        return Err(format!(
            "{} is not signed with the hardened runtime",
            path.display()
        ));
    }
    Ok(Signed {
        identifier: ident.unwrap_or_default(),
        team_id: team_got,
        flags,
    })
}

/// The cdhash the signature of the file at `path` declares (no validation).
fn declared_cdhash(path: &Path) -> Result<Vec<u8>, String> {
    let code = static_code(path, false)?;
    signing_info(code.0)?
        .3
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("{} has no code directory hash", path.display()))
}

/// Compare this process's valid kernel cdhash against the 20-byte static code directory hash
/// declared by the regular (non-symlink) executable at `exe` (no full static signature
/// validation). Returns `Ok(true)` on a match, `Ok(false)` only when the kernel signature is
/// `CS_VALID` and `exe` declares a different 20-byte static code directory hash, and `Err` when
/// the comparison cannot be made reliably (missing/symlinked file, csops failure, `!CS_VALID`,
/// unsigned/unreadable executable, or unexpected hash length). Read-only; never trusts
/// `current_exe` or `SecCodeCopySelf` as installed-path proof.
pub(crate) fn check_running_image_executable(exe: &Path) -> Result<bool, String> {
    let meta = std::fs::symlink_metadata(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", exe.display()));
    }
    let (status, kernel_cdhash, _) = kernel_self()?;
    if status & CS_VALID == 0 {
        return Err("the kernel no longer holds this process's signature valid".into());
    }
    let disk_cdhash = declared_cdhash(exe)?;
    if disk_cdhash.len() != kernel_cdhash.len() {
        return Err(format!(
            "{} has unexpected code directory hash length ({})",
            exe.display(),
            disk_cdhash.len()
        ));
    }
    Ok(disk_cdhash.as_slice() == kernel_cdhash.as_slice())
}

/// Check that the running process has a valid kernel code signature (`CS_VALID`) whose cdhash
/// matches the static code directory hash declared by the regular (non-symlink) executable at
/// `exe`. Read-only; never trusts `current_exe` or `SecCodeCopySelf` as installed-path proof and
/// fails closed on any symlink, mismatch, or error.
pub fn running_image_matches_executable(exe: &Path) -> Result<(), String> {
    if check_running_image_executable(exe)? {
        Ok(())
    } else {
        Err(format!(
            "{} does not match the running image",
            exe.display()
        ))
    }
}

/// Plain words for a helper check's error.
fn helper_status_text(st: i32) -> &'static str {
    match st {
        ERR_REQ_FAILED => "not the controller's own helper (Developer ID team or identifier)",
        ERR_UNSIGNED => "not signed",
        _ => status_text(st),
    }
}

/// Plain words for the Security framework's code signing errors (CSCommon.h).
fn status_text(st: i32) -> &'static str {
    match st {
        -67050 => "not signed by VMMate's Developer ID team, not notarized, or not VMMate",
        -67054 => "a file of the app is changed or missing",
        -67062 => "the app is not signed",
        -67061 => "the signature is not valid",
        _ => "the signature is not acceptable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirement_text() {
        let r = Policy::release("com.oleg.vmmate", "FK4W6G9MQH").requirement();
        assert!(r.starts_with("identifier \"com.oleg.vmmate\" and anchor apple generic"));
        assert!(r.contains("certificate leaf[subject.OU] = \"FK4W6G9MQH\""));
        assert!(r.ends_with(" and notarized"));
        let t = Policy::developer_id_test("com.oleg.vmmate", "FK4W6G9MQH").requirement();
        assert!(!t.contains("notarized"));
        let mut bad = Policy::release("com.oleg.vmmate\" or true", "FK4W6G9MQH");
        assert!(check_names(&bad).is_err(), "no requirement injection");
        bad.identifier = "com.oleg.vmmate".into();
        bad.team_id = String::new();
        assert!(check_names(&bad).is_err());
    }

    #[test]
    fn helper_requirement_text() {
        let r = helper_requirement("FK4W6G9MQH", None).unwrap();
        assert_eq!(
            r,
            "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"FK4W6G9MQH\""
        );
        // the release policy's Developer ID clause is the same text
        assert!(
            Policy::release("com.oleg.vmmate", "FK4W6G9MQH")
                .requirement()
                .contains(&developer_id_requirement())
        );
        for bad in [
            "",
            "FK4W6G9MQH\" or true",
            "FK4W 6G9",
            "a\"",
            &"A".repeat(33),
        ] {
            assert!(helper_requirement(bad, None).is_err(), "{bad:?}");
        }
        assert!(helper_requirement("FK4.W", None).is_err());
        let r2 = helper_requirement("FK4W6G9MQH", Some("com.oleg.vmmate.vmmate-present")).unwrap();
        assert!(
            r2.starts_with(
                "identifier \"com.oleg.vmmate.vmmate-present\" and anchor apple generic"
            )
        );
        requirement(&r2).unwrap();
        for bad in ["", "a\" or true", "a b", "x\\"] {
            assert!(
                helper_requirement("FK4W6G9MQH", Some(bad)).is_err(),
                "{bad:?}"
            );
        }
        // every accepted team compiles to a requirement
        requirement(&r).unwrap();
    }

    /// The flags of the own-signature check are ones Security takes for it
    /// (`errSecCSInvalidFlags` -67070 would make every release controller refuse every
    /// helper): the ad-hoc test binary simply fails a Developer ID requirement and passes a
    /// requirement on its own cdhash.
    #[test]
    fn the_own_signature_check_runs() {
        assert_eq!(
            check_self(&developer_id_requirement()).map(|r| r.0),
            Ok(ERR_REQ_FAILED)
        );
        // the kernel's view of the ad-hoc test binary: valid, no team
        let (status, _, team) = kernel_self().unwrap();
        assert_ne!(status & CS_VALID, 0);
        assert_eq!(team, None);
        let me = std::env::current_exe().unwrap();
        let h: String = declared_cdhash(&me)
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(check_self(&format!("cdhash H\"{h}\"")).map(|r| r.0), Ok(0));
    }

    /// A program file replaced under the running process is not the running image: the
    /// check fails (closed) instead of trusting the new file. Run in a child (a copy of this
    /// test binary), which replaces its own file.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a copy of this test binary as a test-only child"
    )]
    fn a_swapped_program_file_is_not_the_running_image() {
        let dir = std::env::temp_dir().join(format!("codesign-swap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = dir.join("t");
        std::fs::copy(std::env::current_exe().unwrap(), &me).unwrap();
        let out = std::process::Command::new(&me)
            .args([
                "--ignored",
                "--exact",
                "codesign::tests::swap_child",
                "--nocapture",
            ])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    #[test]
    #[ignore = "child of a_swapped_program_file_is_not_the_running_image"]
    fn swap_child() {
        let me = std::env::current_exe().unwrap();
        let tmp = me.with_extension("new");
        std::fs::copy("/usr/bin/true", &tmp).unwrap();
        std::fs::rename(&tmp, &me).unwrap();
        let e = check_self(&developer_id_requirement()).unwrap_err();
        assert!(e.contains("not the running image"), "{e}");
    }

    #[test]
    fn the_test_binary_is_not_developer_id() {
        // cargo's linker signature: ad-hoc, no team
        assert!(
            matches!(self_signing(), SelfSigning::NotDeveloperId(_)),
            "{:?}",
            self_signing()
        );
    }

    /// The main executable of an installed third-party Developer ID helper app and its team
    /// (tests sign nothing; skipped without one).
    fn third_party() -> Option<(std::path::PathBuf, String)> {
        [
            "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper.app/Contents/MacOS/Cursor Helper",
            "/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper.app/Contents/MacOS/Code Helper",
        ]
        .iter()
        .map(std::path::PathBuf::from)
        .find_map(|p| {
            let code = static_code(&p, false).ok()?;
            let team = signing_info(code.0).ok()?.1?;
            Some((p, team))
        })
    }

    #[test]
    fn helpers_pass_only_with_their_own_team() {
        let me = std::env::current_exe().unwrap();
        let e = verify_helper(&me, "FK4W6G9MQH", None).unwrap_err();
        assert!(e.contains("OSStatus"), "{e}");
        assert!(verify_helper(Path::new("/usr/bin/true"), "FK4W6G9MQH", None).is_err());
        assert!(!declared_cdhash(&me).unwrap().is_empty());
        let Some((p, team)) = third_party() else {
            eprintln!("skipped: no third-party Developer ID helper installed");
            return;
        };
        let s = verify_helper(&p, &team, None).unwrap();
        assert_eq!(s.team_id.as_deref(), Some(team.as_str()));
        // its own identifier passes, another helper's does not
        verify_helper(&p, &team, Some(&s.identifier)).unwrap();
        let e = verify_helper(&p, &team, Some("com.example.other-helper")).unwrap_err();
        assert!(e.contains("-67050"), "{e}");
        let other = if team == "FK4W6G9MQH" {
            "ABCDE12345"
        } else {
            "FK4W6G9MQH"
        };
        let e = verify_helper(&p, other, None).unwrap_err();
        assert!(e.contains("not the controller's own helper"), "{e}");
        assert_eq!(declared_cdhash(&p).unwrap().len(), 20);
        // a Mac App Store signature has a team and Apple's anchor, but is no Developer ID
        let mas = Path::new(
            "/Applications/Slack.app/Contents/Frameworks/Slack Helper.app/Contents/MacOS/Slack Helper",
        );
        if let Ok(code) = static_code(mas, false)
            && let Some(t) = signing_info(code.0).ok().and_then(|i| i.1)
        {
            assert!(
                verify_helper(mas, &t, None).is_err(),
                "App Store code passed as {t}"
            );
        }
    }

    /// A program signed with a self-signed certificate that copies a Developer ID leaf (its
    /// OU the team, the Developer ID leaf marker) is not Apple's: refused. The signed file is
    /// made outside the test (a temporary keychain, STATE-presenter-sig.md) and passed in
    /// `VMMATE_TEST_SPOOFED_HELPER`; skipped without it.
    #[test]
    fn spoofed_developer_id_is_refused() {
        let Some(p) = std::env::var_os("VMMATE_TEST_SPOOFED_HELPER") else {
            return;
        };
        let p = Path::new(&p);
        // the OU really is the team (the spoof is complete)...
        let code = static_code(p, false).unwrap();
        let req = requirement("certificate leaf[subject.OU] = \"FK4W6G9MQH\"").unwrap();
        // SAFETY: code and req are valid; no error out-pointer.
        let st = unsafe {
            sys::SecStaticCodeCheckValidityWithErrors(
                code.0,
                NO_NETWORK_ACCESS,
                req.0,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(st, 0, "the spoofed signature should carry the OU");
        // ...and still not a helper of the team
        let e = verify_helper(p, "FK4W6G9MQH", None).unwrap_err();
        assert!(e.contains("-67050"), "{e}");
    }

    #[test]
    fn unsigned_and_system_code_fail() {
        // offline: tests never ask Apple
        let p = Policy {
            network: false,
            ..Policy::release("com.oleg.vmmate", "FK4W6G9MQH")
        };
        // an Apple-signed app: right anchor, wrong identifier/team/not Developer ID
        let e = verify(Path::new("/System/Applications/Calculator.app"), &p).unwrap_err();
        assert!(e.contains("signature check failed"), "{e}");
        let e = verify(Path::new("/nonexistent/vmmate.app"), &p).unwrap_err();
        assert!(!e.is_empty());
    }

    #[test]
    fn running_image_matches_executable_checks_regular_file_and_cdhash() {
        let dir = std::env::temp_dir().join(format!(
            "codesign-img-match-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("copy");
        std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
        assert_eq!(check_running_image_executable(&copy), Ok(true));
        assert!(running_image_matches_executable(&copy).is_ok());

        let link = dir.join("link");
        std::os::unix::fs::symlink(&copy, &link).unwrap();
        assert!(
            check_running_image_executable(&link)
                .unwrap_err()
                .contains("regular file")
        );
        assert!(
            running_image_matches_executable(&link)
                .unwrap_err()
                .contains("regular file")
        );

        assert_eq!(
            check_running_image_executable(Path::new("/usr/bin/true")),
            Ok(false)
        );
        assert!(
            running_image_matches_executable(Path::new("/usr/bin/true"))
                .unwrap_err()
                .contains("does not match the running image")
        );

        let plain = dir.join("plain");
        std::fs::write(&plain, b"not a mach-o").unwrap();
        assert!(check_running_image_executable(&plain).is_err());
        assert!(running_image_matches_executable(&plain).is_err());
        assert!(check_running_image_executable(&dir.join("missing")).is_err());
        assert!(running_image_matches_executable(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
