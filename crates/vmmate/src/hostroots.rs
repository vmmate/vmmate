//! The Mac's system trust roots for Windows' certificate store.
//!
//! Wine's crypt32 fills the Windows root store at each process start from the Security
//! framework (`SecTrustSettingsCopyCertificates` + `SecItemExport`, dlls/crypt32/unixlib.c
//! `load_root_certs`), the legacy keychain API, which needs securityd
//! (`com.apple.SecurityServer`). Allowing that lookup in the sandbox let a guest open a keychain
//! file of its own and make macOS show a keychain password dialog with a name it chose, and it
//! removed the Mach-level barrier in front of keychain files. So the controller, unconfined,
//! exports the system domain's roots once per macOS build into a PEM file under
//! `<home>/cache/trust-roots/`, the environment reads it (one `file-read*` literal in the profile,
//! never writable), and engine patch 0154 ("crypt32 roots from the controller's file")
//! reads the file named by `VMMATE_ROOTS_FILE` instead of calling the Security framework.
//!
//! What is exported: `SecTrustSettingsCopyCertificates(kSecTrustSettingsDomainSystem)`, exactly
//! the set crypt32 imported under the profile that allowed securityd (there the admin and user
//! domains answered nothing: their files are outside the profile). Apple's public roots, the same
//! on every Mac of an OS build. The admin domain (roots an organisation's MDM installed: it would
//! name the employer or a TLS-inspecting proxy) and the user domain (roots the person added) are
//! never exported, so Windows apps do not trust them (a TLS-inspecting proxy breaks them).
//!
//! Trust: made by the controller from the system's own trust settings; nothing is read back from
//! an environment. The cache is keyed by the OS build (`kern.osversion`), so an update that
//! changes the trust store gets a new file; a cached file is checked (PEM blocks only, bounded
//! size) before it is handed out.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Environment variable naming the roots file for crypt32 (engine patch 0154).
pub const ENV: &str = "VMMATE_ROOTS_FILE";
/// Upper bound of a roots file (macOS 27.2: 150 roots, ~250 KB of PEM).
const MAX_FILE: usize = 8 << 20;
/// kSecTrustSettingsDomainSystem.
const SYSTEM_DOMAIN: u32 = 2;
const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";

/// The OS build (`kern.osversion`, e.g. "25A123"), letters and digits only.
pub fn os_build() -> Option<String> {
    let name = c"kern.osversion";
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: a NUL-terminated name, our buffer and its length; no new value.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || len == 0 || len > buf.len() {
        return None;
    }
    let s: String = buf[..len]
        .iter()
        .take_while(|b| **b != 0)
        .map(|b| *b as char)
        .collect();
    (!s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_alphanumeric())).then_some(s)
}

fn base64(d: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(d.len().div_ceil(3) * 4);
    for c in d.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= c.len() {
                out.push(T[((n >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// PEM ("CERTIFICATE" blocks, 64 characters per line) of DER certificates.
pub fn pem(certs: &[Vec<u8>]) -> String {
    let mut out = String::new();
    for c in certs {
        out.push_str(BEGIN);
        out.push('\n');
        let b = base64(c);
        for line in b.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(line).unwrap_or_default());
            out.push('\n');
        }
        out.push_str(END);
        out.push('\n');
    }
    out
}

/// How many certificates a roots file holds, or None when it is not one: only PEM certificate
/// blocks of base64 lines, at least one, and no larger than [`MAX_FILE`].
pub fn valid(b: &[u8]) -> Option<usize> {
    if b.is_empty() || b.len() > MAX_FILE {
        return None;
    }
    let s = std::str::from_utf8(b).ok()?;
    let (mut n, mut inside) = (0usize, false);
    for line in s.lines() {
        match (inside, line) {
            (false, BEGIN) => inside = true,
            (true, END) => {
                inside = false;
                n += 1;
            }
            (true, l)
                if !l.is_empty()
                    && l.len() <= 64
                    && l.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=')) => {}
            _ => return None,
        }
    }
    (!inside && n > 0).then_some(n)
}

/// (home, OS build, file) of the last answer.
static CACHE: Mutex<Option<(PathBuf, String, Option<PathBuf>)>> = Mutex::new(None);

/// The roots file for this OS build (exported once, kept under `<home>/cache/trust-roots/`), or
/// None (no OS build, nothing exported, the home not writable).
pub fn current(home: &Path) -> Option<PathBuf> {
    let build = os_build()?;
    let mut c = CACHE.lock().ok()?;
    if let Some((h, b, p)) = c.as_ref()
        && h == home
        && *b == build
        && p.as_ref().is_some_and(|p| p.is_file())
    {
        return p.clone();
    }
    let dir = home.join("cache/trust-roots");
    let path = dir.join(format!("{build}.pem"));
    // (bounded before it is read: valid() refuses anything larger anyway)
    let ok = std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE as u64)
        && std::fs::read(&path).is_ok_and(|b| valid(&b).is_some());
    let result = if ok {
        Some(path)
    } else {
        (|| {
            let certs = crate::hostprobe::trust_roots_der(SYSTEM_DOMAIN)?;
            let text = pem(&certs);
            valid(text.as_bytes())?;
            std::fs::create_dir_all(&dir).ok()?;
            // what a controller killed mid-export left (its own pid's name), then ours
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    if n.starts_with('.') && n.ends_with(".tmp") {
                        let pid = n
                            .rsplit_once('-')
                            .and_then(|(_, t)| t.strip_suffix(".tmp"))
                            .and_then(|p| p.parse::<i32>().ok());
                        // SAFETY: kill with signal 0 only asks whether the pid exists.
                        let alive = pid.is_some_and(|p| unsafe { libc::kill(p, 0) } == 0);
                        if !alive {
                            let _ = std::fs::remove_file(e.path());
                        }
                    }
                }
            }
            let tmp = dir.join(format!(".{build}-{}.tmp", std::process::id()));
            let written = (|| {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(text.as_bytes())?;
                f.sync_all()
            })();
            if written.is_err() || std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
                return None;
            }
            Some(path)
        })()
    };
    let result = result.map(|p| crate::policy::real_path(&p));
    *c = Some((home.to_path_buf(), build, result.clone()));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_vectors() {
        for (i, o) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(i.as_bytes()), o, "{i}");
        }
    }

    #[test]
    fn pem_round_trips_through_the_check() {
        let certs = vec![vec![0x30u8; 100], vec![1u8; 1], (0..=255u8).collect()];
        let p = pem(&certs);
        assert_eq!(valid(p.as_bytes()), Some(3));
        assert!(p.lines().all(|l| l.len() <= 64));
        // anything else in the file refuses it
        assert_eq!(valid(b""), None);
        assert_eq!(valid(format!("{p}x\n").as_bytes()), None);
        assert_eq!(valid(format!("{BEGIN}\nQUJD\n").as_bytes()), None);
        assert_eq!(valid(format!("{BEGIN}\nQU JD\n{END}\n").as_bytes()), None);
        assert_eq!(valid(&vec![b'A'; MAX_FILE + 1]), None);
    }

    #[test]
    fn exports_this_macs_system_roots_once_per_build() {
        let home = std::env::temp_dir().join(format!("vmm-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let Some(p) = current(&home) else {
            panic!("no system trust roots exported")
        };
        let n = valid(&std::fs::read(&p).unwrap()).unwrap();
        assert!(n >= 50, "{n} roots");
        assert!(p.ends_with(format!("{}.pem", os_build().unwrap())));
        // the same file again, from the process cache
        assert_eq!(current(&home), Some(p));
        let _ = std::fs::remove_dir_all(&home);
    }
}
