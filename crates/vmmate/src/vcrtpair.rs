//! The Visual C++ runtime pair before a launch (docs/designs/alters-start.md):
//! `VMMATE_VCRT_REPAIR` (on unless `0` since the all-on build; `log` only reports). A
//! redistributable's upgrade can leave System32 with a native
//! `vcruntime140_1`/`msvcp140` and no `vcruntime140.dll` (The Alters' Steam redist, VC 14.51 over 14.44 on
//! an arm64 engine). Every x64 program that loads the runtime then fails
//! with c0000135, and UE's bootstrapper waits forever in its "install the prerequisites" dialog.
//!
//! Before the launch, [`vmmate_compatdb::vcrt::broken_pairs`] reads the runtime in System32 as an
//! x64 process sees it. When a pair is broken, the registered VC++ redistributables repair
//! themselves, as Windows' install resiliency would for a missing key file: each Burn bundle's own
//! `/repair /quiet /norestart` from its cached exe (which carries every package), else Windows
//! Installer's "reinstall missing files" (`msiexec /fp {ProductCode} /qn /norestart`), until the pairs
//! are whole ([`vmmate_compatdb::vcrt::repairs`]). Nothing is downloaded and the controller writes no
//! DLL; the check is read-only and bounded, and it never blocks a launch.
//!
//! Bounded: one [`BUDGET_MS`] for the whole repair, which stops after the first Windows
//! Installer repair that changes nothing; a repair that leaves the pairs broken records the runtime
//! files' sizes and times in `<envs>/<id>.vcrt`, and later launches skip the repair until those
//! change. The repair runs refuse a live app (`RunOptions::refuse_join`, under the run lock) and
//! only the first takes the automatic snapshot.

use serde_json::{Value, json};

use crate::runtime::{RunOptions, Runtime};

/// The switch (`VMMATE_VCRT_REPAIR`): `1` repairs, `log` only reports.
pub const SWITCH: &str = "VCRT_REPAIR";

/// One repair's limit (Windows Installer reinstalling a handful of files; Wine's msiexec start
/// included).
const REPAIR_TIMEOUT_MS: u64 = 180_000;

/// The whole repair's limit before a launch (every run together).
const BUDGET_MS: u64 = 240_000;

/// Below this much budget left, no further repair starts.
const MIN_RUN_MS: u64 = 15_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Log,
    Repair,
}

impl Mode {
    pub fn of(v: Option<&str>) -> Self {
        match v.map(str::trim) {
            Some("0") => Mode::Off,
            Some("log") => Mode::Log,
            _ => Mode::Repair,
        }
    }

    fn current() -> Self {
        let v = std::env::var(format!("{}{SWITCH}", vmmate_brand::ENV_PREFIX)).ok();
        Mode::of(v.as_deref())
    }
}

/// The broken pairs in the environment's System32 (read without following links, each file
/// capped). Only a missing file counts as absent: a file that cannot be read (a link, no regular
/// file, over the cap, an I/O error) skips the check.
fn broken(dir: &std::path::Path) -> Vec<vmmate_compatdb::vcrt::Broken> {
    let s32 = dir.join("drive_c/windows/system32");
    if crate::env::no_symlinks_in_parents(dir, &s32.join("x")).is_err() {
        return vec![];
    }
    let mut unreadable = false;
    let gaps = vmmate_compatdb::vcrt::broken_pairs(|name| {
        match crate::guestfs::read_capped(dir, &s32.join(name), vmmate_compatdb::vcrt::MAX_FILE) {
            Ok(b) => Some(b),
            Err(crate::error::Error::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                None
            }
            Err(_) => {
                unreadable = true;
                None
            }
        }
    });
    if unreadable { vec![] } else { gaps }
}

/// The runtime files' sizes and modification times (links not followed): the failed-repair
/// marker's key.
fn runtime_key(dir: &std::path::Path) -> String {
    let s32 = dir.join("drive_c/windows/system32");
    vmmate_compatdb::vcrt::runtime_key(|name| {
        let m = std::fs::symlink_metadata(s32.join(name)).ok()?;
        let t = m.modified().ok()?;
        let ns = t
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(-1);
        Some((m.len(), ns))
    })
}

/// Whether a repair already failed on exactly these runtime files (the marker holds their key).
fn failed_before(marker: &std::path::Path, key: &str) -> bool {
    std::fs::read_to_string(marker).is_ok_and(|m| m == key)
}

impl Runtime {
    /// The pre-launch check (and, with `VMMATE_VCRT_REPAIR=1`, repair) of the environment's x64 C
    /// runtime. None when off, when nothing is broken, or for a guarded or busy environment
    /// (msiexec never runs next to a live app or under input_only). Advisory: errors are
    /// reported in the value, never returned.
    pub fn vcrt_before_launch(&self, id: &str, opts: &RunOptions) -> Option<Value> {
        let mode = Mode::current();
        if mode == Mode::Off {
            return None;
        }
        let meta = self.meta(id).ok()?;
        let gaps = broken(&meta.dir);
        if gaps.is_empty() {
            return None;
        }
        let mut out = json!({"switch": format!("VMMATE_{SWITCH}"), "broken": gaps});
        eprintln!(
            "vmmate: environment {id}: VC++ runtime pairs broken for x64: {}",
            out["broken"]
        );
        if mode == Mode::Log {
            out["repair"] = json!("off (VMMATE_VCRT_REPAIR=log)");
            return Some(out);
        }
        if self.input_only_on(id) || self.env_busy(id) {
            out["repair"] = json!("skipped: the environment is guarded or busy");
            return Some(out);
        }
        let reg = crate::guestfs::read_capped_one_link(
            &meta.dir,
            &meta.dir.join("system.reg"),
            256 << 20,
        )
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
        let plan = vmmate_compatdb::vcrt::repairs(&reg);
        if plan.is_empty() {
            out["repair"] = json!("no VC++ redistributable is registered: nothing to repair from");
            return Some(out);
        }
        let marker = self.meta_path(id).with_extension("vcrt");
        if failed_before(&marker, &runtime_key(&meta.dir)) {
            out["repair"] =
                json!("skipped: failed before (the runtime files have not changed since)");
            return Some(out);
        }
        let mut opts = RunOptions {
            refuse_join: true,
            ..opts.clone()
        };
        let start = std::time::Instant::now();
        let mut before = gaps.len();
        let mut refused = false;
        let mut runs = vec![];
        for p in &plan {
            let left_ms = BUDGET_MS.saturating_sub(start.elapsed().as_millis() as u64);
            if left_ms < MIN_RUN_MS {
                runs.push(
                    json!({"repair": p, "error": "skipped: the repair's time budget is spent"}),
                );
                break;
            }
            let r = self.run_to_completion(
                id,
                &p.program,
                &p.args,
                left_ms.min(REPAIR_TIMEOUT_MS),
                &opts,
                None,
            );
            opts.snapshot_taken = true;
            let left = broken(&meta.dir);
            runs.push(json!({
                "repair": p,
                "exit_code": r.as_ref().ok().and_then(|v| v["exit_code"].as_i64()),
                "error": r.as_ref().err().map(ToString::to_string),
                "broken_after": left.len(),
            }));
            refused = matches!(r, Err(crate::error::Error::Busy(_)));
            let useless_msi = p.program == vmmate_compatdb::vcrt::MSIEXEC && left.len() >= before;
            if left.is_empty() || refused || useless_msi {
                break;
            }
            before = left.len();
        }
        let left = broken(&meta.dir);
        if left.is_empty() {
            let _ = std::fs::remove_file(&marker);
        } else if !refused {
            let _ = std::fs::write(&marker, runtime_key(&meta.dir));
        }
        out["repair"] = json!({"runs": runs, "fixed": left.is_empty(), "broken_after": left});
        eprintln!(
            "vmmate: environment {id}: VC++ runtime repair: {}",
            out["repair"]
        );
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed repair is skipped only while the runtime files keep the key it recorded.
    #[test]
    fn failed_repair_marker_skips_until_the_runtime_changes() {
        let root = std::env::temp_dir().join(format!("vmm-vcrtmark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let s32 = root.join("drive_c/windows/system32");
        std::fs::create_dir_all(&s32).unwrap();
        std::fs::write(s32.join("vcruntime140_1.dll"), b"MZ").unwrap();
        let marker = root.join("e1.vcrt");
        let key = runtime_key(&root);
        assert!(!failed_before(&marker, &key), "no marker: repair");
        std::fs::write(&marker, &key).unwrap();
        assert!(failed_before(&marker, &runtime_key(&root)));
        std::fs::write(s32.join("vcruntime140.dll"), b"MZ").unwrap();
        assert!(
            !failed_before(&marker, &runtime_key(&root)),
            "a new file: repair again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn switch_values() {
        assert_eq!(Mode::of(None), Mode::Repair, "on since the all-on build");
        assert_eq!(Mode::of(Some("0")), Mode::Off, "the kill switch");
        assert_eq!(Mode::of(Some(" 0 ")), Mode::Off);
        assert_eq!(Mode::of(Some("")), Mode::Repair);
        assert_eq!(Mode::of(Some("yes")), Mode::Repair);
        assert_eq!(Mode::of(Some("log")), Mode::Log);
        assert_eq!(Mode::of(Some(" 1 ")), Mode::Repair);
    }

    /// The pair logic is vmmate-compatdb's (tested on Linux there); here, the environment's
    /// System32 is read only through real folders: a link in its place reads as nothing to check,
    /// and a file that is no PE image breaks nothing.
    #[test]
    fn reads_system32_without_links() {
        let root = std::env::temp_dir().join(format!("vmm-vcrtpair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let s32 = root.join("drive_c/windows/system32");
        std::fs::create_dir_all(&s32).unwrap();
        assert!(broken(&root).is_empty());
        std::fs::write(s32.join("vcruntime140_1.dll"), b"MZ not a dll").unwrap();
        assert!(broken(&root).is_empty());
        let other = root.join("other");
        std::fs::rename(&s32, &other).unwrap();
        std::os::unix::fs::symlink(&other, &s32).unwrap();
        assert!(broken(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
