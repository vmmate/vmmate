//! App versions: `CFBundleShortVersionString` (the packaged release version, "X.Y.Z", optionally
//! with a pre-release tag "0.2.0-rc1") and `CFBundleVersion` (a strictly increasing numeric build
//! number). An update is newer when its build number is greater and its short version is not
//! lower: both must move forward, never back.

use std::cmp::Ordering;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppVersion {
    /// (major, minor, patch)
    pub short: (u64, u64, u64),
    /// The short version as written, for messages.
    pub text: String,
    pub build: u64,
}

impl AppVersion {
    pub fn parse(short: &str, build: &str) -> Option<AppVersion> {
        Some(AppVersion {
            short: parse_short(short)?,
            text: short.to_string(),
            build: parse_build(build)?,
        })
    }

    /// Whether `self` is an update over `cur`: a greater build and a short version not lower.
    pub fn newer_than(&self, cur: &AppVersion) -> bool {
        self.build > cur.build && self.short.cmp(&cur.short) != Ordering::Less
    }

    /// The version of the app bundle at `app` (its Info.plist, read with /usr/bin/plutil).
    pub fn of_bundle(app: &Path) -> Result<AppVersion, String> {
        let plist = app.join("Contents/Info.plist");
        let short = plist_string(&plist, "CFBundleShortVersionString")?;
        let build = plist_string(&plist, "CFBundleVersion")?;
        AppVersion::parse(&short, &build).ok_or_else(|| {
            format!(
                "unexpected version {short:?} build {build:?} in {}",
                plist.display()
            )
        })
    }
}

impl std::fmt::Display for AppVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.text, self.build)
    }
}

/// The running app bundle's short version (`CFBundleShortVersionString` via
/// [`AppVersion::of_bundle`]), or `fallback` when unavailable or not running from a bundle.
pub fn current_short_or(fallback: &str) -> String {
    #[cfg(target_os = "macos")]
    if let Some(app) = crate::install::running_app()
        && let Ok(v) = AppVersion::of_bundle(&app)
    {
        return v.text;
    }
    fallback.to_string()
}

/// "X.Y.Z" or "X.Y.Z-tag" (tag: letters, digits, dots); at most 3 numeric parts.
pub fn parse_short(s: &str) -> Option<(u64, u64, u64)> {
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    let (num, tag) = match s.split_once('-') {
        Some((n, t)) => (n, Some(t)),
        None => (s, None),
    };
    if let Some(t) = tag
        && (t.is_empty() || !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '.'))
    {
        return None;
    }
    let parts: Vec<&str> = num.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut v = [0u64; 3];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || p.len() > 9 || !p.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        v[i] = p.parse().ok()?;
    }
    Some((v[0], v[1], v[2]))
}

/// A build number: digits only, 1..=18 of them.
pub fn parse_build(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 18 || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// UTC day (days since 1970-01-01) from a 12-digit `YYYYMMDDHHMM` build number.
pub fn build_day(build: u64) -> Option<u16> {
    if !(100_000_000_000..=999_999_999_999).contains(&build) {
        return None;
    }
    let minute = build % 100;
    let hour = (build / 100) % 100;
    let dom = (build / 10_000) % 100;
    let month = (build / 1_000_000) % 100;
    let year = build / 100_000_000;
    if year < 2020 || !(1..=12).contains(&month) || hour >= 24 || minute >= 60 {
        return None;
    }
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_dom = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if dom == 0 || dom > max_dom {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + dom - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u16::try_from(days).ok()
}

/// One string value of a property list (`plutil -extract <key> raw`).
pub fn plist_string(plist: &Path, key: &str) -> Result<String, String> {
    let out = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(plist)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("plutil: {e}"))?;
    if !out.status.success() {
        return Err(format!("{} has no {key}", plist.display()));
    }
    let s = String::from_utf8(out.stdout).map_err(|_| format!("{key} is not UTF-8"))?;
    Ok(s.trim_end_matches('\n').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str, b: u64) -> AppVersion {
        AppVersion::parse(s, &b.to_string()).unwrap()
    }

    #[test]
    fn ordering_needs_both_to_move_forward() {
        let cur = v("0.1.0", 202610210632);
        assert!(
            v("0.1.0", 202610250900).newer_than(&cur),
            "same version, later build (an rc)"
        );
        assert!(v("0.2.0", 202611010000).newer_than(&cur));
        assert!(!v("0.1.0", 202610210632).newer_than(&cur), "same build");
        assert!(!v("0.2.0", 202610200000).newer_than(&cur), "older build");
        assert!(!v("0.0.9", 202612010000).newer_than(&cur), "lower version");
        assert!(v("1.0.0-rc1", 202612010000).newer_than(&cur));
    }

    #[test]
    fn parsing_is_strict() {
        assert_eq!(parse_short("0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_short("10.20.30-rc.2"), Some((10, 20, 30)));
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3-",
            "1.2.3-a b",
            "-1.2.3",
            "1..3",
        ] {
            assert_eq!(parse_short(bad), None, "{bad:?}");
        }
        assert_eq!(parse_build("202610210632"), Some(202610210632));
        for bad in ["", "12a", "-1", "1234567890123456789", " 1"] {
            assert_eq!(parse_build(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn current_short_or_falls_back_outside_bundle() {
        assert_eq!(current_short_or("0.1.0"), "0.1.0");
    }

    #[test]
    fn build_day_checks_calendar_and_range() {
        assert_eq!(build_day(202_001_010_000), Some(18_262));
        assert_eq!(build_day(202_002_292_359), Some(18_321));
        assert_eq!(build_day(202_402_291_200), Some(19_782));
        assert_eq!(build_day(202_611_011_200), Some(20_758));
        assert_eq!(build_day(214_906_062_359), Some(u16::MAX));
        for bad in [
            0,
            20_261_101_120,    // 11 digits
            2_026_110_112_000, // 13 digits
            201_912_312_359,   // before 2020
            202_502_291_200,   // non-leap Feb 29
            210_002_291_200,   // century non-leap Feb 29
            202_604_311_200,   // April 31
            202_600_011_200,   // month 0
            202_613_011_200,   // month 13
            202_601_001_200,   // day 0
            202_601_321_200,   // day 32
            202_604_012_400,   // 24:00
            202_604_012_360,   // minute 60
            214_906_070_000,   // overflows u16
            240_002_290_000,   // overflows u16
        ] {
            assert_eq!(build_day(bad), None, "{bad}");
        }
    }
}
