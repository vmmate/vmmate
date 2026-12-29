//! The environment's own machine name (Windows apps see nothing of the Mac unless
//! granted).
//!
//! Wine names the Windows machine after the Mac: wineboot copies `gethostname()` (with the
//! `.local` domain from `getaddrinfo`) into the ComputerName and Tcpip keys and the volatile
//! environment, and ws2_32's `gethostname` returns the host's name. On a Mac that name is
//! usually the owner's ("Annas-MacBook-Air"). Instead every environment gets a generated
//! name, `VMMATE-XXXXXX`, derived from its directory name, so it is stable for the
//! environment and differs between environments:
//! - [`scrub`] rewrites the names the base was created with in the clone's registry
//!   (system.reg: ComputerName, ActiveComputerName, Tcpip Hostname/NV Hostname,
//!   Domain/NV Domain; user.reg: USERDOMAIN, LOGONSERVER) before its first boot;
//! - the policy passes the same name to every confined process as `VMMATE_HOSTNAME`, which
//!   ws2_32's unix `gethostname` (engine patch 0141) and the namespace's own-name check use.
//!
//! **Base identity**: a base can ask that every environment forked
//! from it keeps the base's identity instead (`vmmate base-identity <base> keep`, a CLI step
//! of the person; no MCP tool sets it). The base then has a record
//! `<bases root>/.identity/<base>.json` (outside every environment, written only by the
//! controller) holding a seed of 16 random bytes made once by `getentropy`, never from
//! anything of the Mac. An environment created from it copies the seed into its own record
//! (`EnvMeta::identity_seed`), and its machine name is [`seed_host_name`] of the seed: the
//! same for the base and all its forks. The other identity values an app can read are already
//! the same for a base and its forks: MachineGuid, the product id and the volume serial come
//! from the base's files, the virtual adapter's MAC is one constant (`nsi.rs VIRTUAL_MAC`),
//! and the SMBIOS serial/UUID and disk serials are hidden from every environment.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// `VMMATE-` and six characters of `h` (letters and digits; 15 characters at most, as
/// NetBIOS allows).
fn name_of_hash(mut h: u64) -> String {
    let mut s = String::from("VMMATE-");
    for _ in 0..6 {
        s.push(ALPHABET[(h % ALPHABET.len() as u64) as usize] as char);
        h /= ALPHABET.len() as u64;
    }
    s
}

/// The generated name for an environment directory: `VMMATE-` and six characters from the
/// directory name's hash.
pub fn env_host_name(dir: &Path) -> String {
    let id = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    name_of_hash(h)
}

/// The machine name of a base identity seed (see the module doc): `VMMATE-` and six
/// characters of the seed's SHA-256.
pub fn seed_host_name(seed: &str) -> String {
    let d = crate::util::sha256_hex(format!("vmmate base identity\0{seed}").as_bytes());
    name_of_hash(u64::from_str_radix(d.get(..16).unwrap_or("0"), 16).unwrap_or(0))
}

/// Whether the environments of a base keep its identity or get their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdentityMode {
    /// Every environment forked from the base has the base's identity.
    #[serde(rename = "base")]
    Base,
    /// Every environment has its own (the default, as without a record).
    #[serde(rename = "per-env")]
    PerEnv,
}

/// A base's identity record (`<bases root>/.identity/<base>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseIdentity {
    pub identity: IdentityMode,
    /// 32 lowercase hex digits: 16 bytes from `getentropy`, made once per base family.
    pub seed: String,
    /// The machine name the family keeps instead of the seed's: set when a snapshot keeps the
    /// identity of an environment that had its own name ([`env_host_name`]), so an environment
    /// restored from the snapshot is the same machine (base_snapshot `keep_identity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
}

impl BaseIdentity {
    /// The seed environments forked from the base get: only in `base` mode.
    pub fn env_seed(&self) -> Option<&str> {
        (self.identity == IdentityMode::Base).then_some(self.seed.as_str())
    }

    /// The identity environments forked from the base get: only in `base` mode.
    pub fn env_identity(&self) -> Option<EnvIdentity> {
        self.env_seed().map(|seed| EnvIdentity {
            seed: seed.to_string(),
            host_name: self.host_name.clone(),
        })
    }
}

/// The identity an environment takes from its base (`EnvMeta::identity_seed` and
/// `identity_host_name`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvIdentity {
    pub seed: String,
    pub host_name: Option<String>,
}

impl EnvIdentity {
    /// The machine name: the kept one when it is well formed, else the seed's.
    pub fn host_name(&self) -> String {
        identity_host_name(&self.seed, self.host_name.as_deref())
    }
}

/// The machine name of an identity: `host_name` when it is one of ours (`VMMATE-` and six
/// characters of the alphabet), else the seed's.
pub fn identity_host_name(seed: &str, host_name: Option<&str>) -> String {
    match host_name.filter(|n| valid_host_name(n)) {
        Some(n) => n.to_string(),
        None => seed_host_name(seed),
    }
}

/// A generated machine name: `VMMATE-` and six characters of [`ALPHABET`].
pub fn valid_host_name(s: &str) -> bool {
    s.strip_prefix("VMMATE-")
        .is_some_and(|t| t.len() == 6 && t.bytes().all(|b| ALPHABET.contains(&b)))
}

/// A seed is exactly 32 lowercase hex digits.
pub fn valid_seed(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A new seed: 16 bytes from the kernel's entropy source (never from the Mac's names,
/// addresses or hardware ids).
pub fn new_seed() -> Result<String> {
    let mut b = [0u8; 16];
    // SAFETY: getentropy writes exactly 16 bytes (at most 256 allowed) into our 16-byte buffer.
    if unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) } != 0 {
        return Err(Error::PolicyViolation("getentropy failed".into()));
    }
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Where base `name`'s identity record lives under the bases root (a dot directory, which
/// no base name can be).
pub fn identity_path(bases_root: &Path, name: &str) -> PathBuf {
    bases_root.join(".identity").join(format!("{name}.json"))
}

/// Base `name`'s identity record, if it has one. A record that is not a plain file of the
/// expected shape is an error (never silently per-env).
pub fn read_identity(bases_root: &Path, name: &str) -> Result<Option<BaseIdentity>> {
    use std::os::unix::fs::OpenOptionsExt;
    let p = identity_path(bases_root, name);
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&p)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io_path("open", &p, e)),
    };
    let not_a_record =
        || Error::InvalidArgument(format!("{} is not a base identity record", p.display()));
    if !f
        .metadata()
        .map_err(|e| Error::io_path("stat", &p, e))?
        .is_file()
    {
        return Err(not_a_record());
    }
    let mut text = String::new();
    f.take(4096)
        .read_to_string(&mut text)
        .map_err(|e| Error::io_path("read", &p, e))?;
    let rec: BaseIdentity = serde_json::from_str(&text).map_err(|_| not_a_record())?;
    if !valid_seed(&rec.seed)
        || rec
            .host_name
            .as_deref()
            .is_some_and(|n| !valid_host_name(n))
    {
        return Err(not_a_record());
    }
    Ok(Some(rec))
}

/// Write (Some) or remove (None) base `name`'s identity record.
pub fn write_identity(bases_root: &Path, name: &str, rec: Option<&BaseIdentity>) -> Result<()> {
    let p = identity_path(bases_root, name);
    let Some(rec) = rec else {
        return match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(Error::io_path("remove", &p, e))
            }
            _ => Ok(()),
        };
    };
    if !valid_seed(&rec.seed) {
        return Err(Error::InvalidArgument("invalid base identity seed".into()));
    }
    if rec
        .host_name
        .as_deref()
        .is_some_and(|n| !valid_host_name(n))
    {
        return Err(Error::InvalidArgument("invalid kept machine name".into()));
    }
    let dir = bases_root.join(".identity");
    if let Err(e) = std::fs::create_dir(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(Error::io_path("create", &dir, e));
    }
    let m = std::fs::symlink_metadata(&dir).map_err(|e| Error::io_path("stat", &dir, e))?;
    if !m.is_dir() {
        return Err(Error::InvalidArgument(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| Error::io_path("chmod", &dir, e))?;
    }
    let bytes = serde_json::to_vec_pretty(rec)
        .map_err(|e| Error::io("serialize base identity", e.into()))?;
    crate::policy::write_durable(&p, &bytes)
}

/// Set `name` = `value` (a string value) in every listed key of a Wine .reg text where the
/// value already exists. Returns the edited text and whether anything changed.
fn set_values(text: &str, keys: &[&str], names: &[&str], value: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut in_key = false;
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        if line.starts_with('[') {
            in_key = keys.iter().any(|k| {
                line.get(1..)
                    .and_then(|l| l.strip_prefix(k))
                    .is_some_and(|rest| rest.starts_with(']'))
            });
        } else if in_key
            && let Some(name) = names
                .iter()
                .find(|n| line.starts_with(&format!("\"{n}\"=\"")))
        {
            let new = format!("\"{name}\"=\"{value}\"\n");
            if line != new {
                changed = true;
            }
            out.push_str(&new);
            continue;
        }
        out.push_str(line);
    }
    (out, changed)
}

/// Rewrite the machine names in a stopped prefix's registry to `name` (see the module doc).
/// Returns what changed. The prefix is guest-writable: both files are read and written only
/// through `services::read_reg`/`write_reg` (guestfs: never through a planted link, capped).
pub fn scrub(prefix: &Path, name: &str) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    let sys = prefix.join("system.reg");
    if let Some(text) = crate::services::read_reg(&sys)? {
        let cn = [
            "System\\\\ControlSet001\\\\Control\\\\ComputerName\\\\ComputerName",
            "System\\\\ControlSet001\\\\Control\\\\ComputerName\\\\ActiveComputerName",
        ];
        let tcpip = ["System\\\\ControlSet001\\\\Services\\\\Tcpip\\\\Parameters"];
        let (t, a) = set_values(&text, &cn, &["ComputerName"], name);
        let (t, b) = set_values(&t, &tcpip, &["Hostname", "NV Hostname"], name);
        let (t, c) = set_values(&t, &tcpip, &["Domain", "NV Domain"], "");
        if a || b || c {
            crate::services::write_reg(&sys, &t)?;
            changed.push("system.reg".into());
        }
    }
    let user = prefix.join("user.reg");
    if let Some(text) = crate::services::read_reg(&user)? {
        let env = ["Volatile Environment"];
        let (t, a) = set_values(&text, &env, &["USERDOMAIN"], name);
        let (t, b) = set_values(&t, &env, &["LOGONSERVER"], &format!("\\\\\\\\{name}"));
        if a || b {
            crate::services::write_reg(&user, &t)?;
            changed.push("user.reg".into());
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_stable_short_and_distinct() {
        let a = env_host_name(Path::new("/x/prefixes/0e7b173ba164c674"));
        assert_eq!(a, env_host_name(Path::new("/y/0e7b173ba164c674")));
        assert_ne!(a, env_host_name(Path::new("/x/prefixes/0e7b173ba164c675")));
        assert!(a.starts_with("VMMATE-") && a.len() == 13 && a.len() <= 15);
        assert!(
            a[7..]
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        );
        // scripts/unitrun.py env_host_name computes the same name for the test runners
        assert_eq!(a, "VMMATE-AGTFUY");
    }

    #[test]
    fn kept_host_names() {
        let seed = "0123456789abcdef0123456789abcdef";
        let own = env_host_name(Path::new("/x/prefixes/704ab233c8549d29"));
        assert!(valid_host_name(&own));
        assert!(valid_host_name(&seed_host_name(seed)));
        for bad in [
            "",
            "VMMATE-",
            "VMMATE-ABCDE",
            "VMMATE-ABCDEFG",
            "VMMATE-abcdef",
            "VMMATE-ABCDE1",
            "ANNAS-MACBOOK",
        ] {
            assert!(!valid_host_name(bad), "{bad}");
        }
        assert_eq!(identity_host_name(seed, Some(&own)), own);
        assert_eq!(identity_host_name(seed, None), seed_host_name(seed));
        assert_eq!(
            identity_host_name(seed, Some("Annas-MacBook-Air")),
            seed_host_name(seed)
        );
        let rec = BaseIdentity {
            identity: IdentityMode::Base,
            seed: seed.into(),
            host_name: Some(own.clone()),
        };
        assert_eq!(rec.env_identity().unwrap().host_name(), own);
        let per = BaseIdentity {
            identity: IdentityMode::PerEnv,
            ..rec.clone()
        };
        assert_eq!(per.env_identity(), None);
        let old: BaseIdentity =
            serde_json::from_str(&format!(r#"{{"identity":"base","seed":"{seed}"}}"#)).unwrap();
        assert_eq!(old.host_name, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("host_name"));
        let back: BaseIdentity =
            serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn base_identity_seeds_and_records() {
        let a = new_seed().unwrap();
        let b = new_seed().unwrap();
        assert!(valid_seed(&a) && valid_seed(&b));
        assert_ne!(a, b);
        assert!(!valid_seed("0123456789ABCDEF0123456789abcdef"));
        assert!(!valid_seed("0123"));
        // the name is the seed's alone: stable, short, distinct
        let n = seed_host_name(&a);
        assert_eq!(n, seed_host_name(&a));
        assert_ne!(n, seed_host_name(&b));
        assert!(n.starts_with("VMMATE-") && n.len() == 13);
        assert_eq!(
            seed_host_name("00000000000000000000000000000000"),
            seed_host_name("00000000000000000000000000000000")
        );

        let root = std::env::temp_dir().join(format!("vmmate-baseid-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(read_identity(&root, "b").unwrap(), None);
        let rec = BaseIdentity {
            identity: IdentityMode::Base,
            seed: a.clone(),
            host_name: None,
        };
        write_identity(&root, "b", Some(&rec)).unwrap();
        assert_eq!(read_identity(&root, "b").unwrap(), Some(rec.clone()));
        assert_eq!(rec.env_seed(), Some(a.as_str()));
        let per = BaseIdentity {
            identity: IdentityMode::PerEnv,
            ..rec
        };
        assert_eq!(per.env_seed(), None);
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(root.join(".identity")).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o700);
        }
        // malformed records are errors, never "per-env"
        std::fs::write(
            identity_path(&root, "c"),
            "{\"identity\":\"base\",\"seed\":\"x\"}",
        )
        .unwrap();
        assert!(read_identity(&root, "c").is_err());
        std::fs::write(
            identity_path(&root, "d"),
            format!("{{\"identity\":\"base\",\"seed\":\"{a}\",\"x\":1}}"),
        )
        .unwrap();
        assert!(read_identity(&root, "d").is_err());
        std::os::unix::fs::symlink(identity_path(&root, "b"), identity_path(&root, "e")).unwrap();
        assert!(read_identity(&root, "e").is_err());
        write_identity(&root, "b", None).unwrap();
        assert_eq!(read_identity(&root, "b").unwrap(), None);
        write_identity(&root, "b", None).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn scrub_replaces_the_macs_names() {
        let d = std::env::temp_dir().join(format!("vmmate-hostid-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("system.reg"),
            "WINE REGISTRY Version 2\n\n[System\\\\ControlSet001\\\\Control\\\\ComputerName\\\\ComputerName] 1\n#time=1\n\"ComputerName\"=\"MACBOOK-AIR\"\n\n[System\\\\ControlSet001\\\\Services\\\\Tcpip\\\\Parameters] 1\n\"DataBasePath\"=\"C:\\\\windows\"\n\"Domain\"=\"local\"\n\"Hostname\"=\"MacBook-Air\"\n\n[System\\\\ControlSet001\\\\Services\\\\Tcpip6\\\\Parameters] 1\n\"Hostname\"=\"keep\"\n",
        )
        .unwrap();
        std::fs::write(
            d.join("user.reg"),
            "WINE REGISTRY Version 2\n\n[Volatile Environment] 1\n\"LOGONSERVER\"=\"\\\\\\\\MACBOOK-AIR\"\n\"USERDOMAIN\"=\"MACBOOK-AIR\"\n\"USERNAME\"=\"crossover\"\n",
        )
        .unwrap();
        let ch = scrub(&d, "VMMATE-ABC234").unwrap();
        assert_eq!(ch, ["system.reg", "user.reg"]);
        let s = std::fs::read_to_string(d.join("system.reg")).unwrap();
        assert!(s.contains("\"ComputerName\"=\"VMMATE-ABC234\""));
        assert!(s.contains("\"Hostname\"=\"VMMATE-ABC234\""));
        assert!(s.contains("\"Domain\"=\"\""));
        assert!(s.contains("\"Hostname\"=\"keep\"")); // other keys untouched
        assert!(!s.to_lowercase().contains("macbook"));
        let u = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(u.contains("\"USERDOMAIN\"=\"VMMATE-ABC234\""));
        assert!(u.contains("\"LOGONSERVER\"=\"\\\\\\\\VMMATE-ABC234\""));
        assert!(u.contains("\"USERNAME\"=\"crossover\""));
        assert!(!u.to_lowercase().contains("macbook"));
        // a second scrub changes nothing
        assert!(scrub(&d, "VMMATE-ABC234").unwrap().is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
