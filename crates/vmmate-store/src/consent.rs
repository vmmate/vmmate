//! Per-component consent for Microsoft runtimes that VMMate downloads on the person's behalf.
//!
//! Only the menu-bar app writes [`FILE`], from the person's own click. The controller only reads
//! it and refuses to download or install a component without an agreement recorded for its current
//! terms URL.

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

/// Consent record file inside the data folder (`home`).
pub const FILE: &str = "component-consent.json";

const MAX_BYTES: u64 = 64 * 1024;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A Microsoft runtime component that requires the person's agreement before VMMate downloads or
/// installs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Component {
    VisualCpp,
    WebView2,
    DirectX,
}

impl Component {
    pub const ALL: [Component; 3] = [
        Component::VisualCpp,
        Component::WebView2,
        Component::DirectX,
    ];

    /// Stable identifier used in JSON files and state keys.
    pub fn id(self) -> &'static str {
        match self {
            Component::VisualCpp => "visual-cpp",
            Component::WebView2 => "webview2",
            Component::DirectX => "directx",
        }
    }

    /// Parse a component identifier.
    pub fn from_id(id: &str) -> Option<Component> {
        match id {
            "visual-cpp" => Some(Component::VisualCpp),
            "webview2" => Some(Component::WebView2),
            "directx" => Some(Component::DirectX),
            _ => None,
        }
    }

    /// User-facing product name.
    pub fn name(self) -> &'static str {
        match self {
            Component::VisualCpp => "Microsoft Visual C++ Runtime",
            Component::WebView2 => "Microsoft Edge WebView2 Runtime",
            Component::DirectX => "Microsoft DirectX Runtime (June 2010)",
        }
    }

    /// URL of Microsoft's license terms for this component.
    ///
    /// For WebView2, Microsoft shows this licence on that page when a download is chosen; it has
    /// no page of its own.
    pub fn terms_url(self) -> &'static str {
        match self {
            Component::VisualCpp => {
                "https://visualstudio.microsoft.com/license-terms/vs2022-cruntime/"
            }
            Component::WebView2 => "https://developer.microsoft.com/microsoft-edge/webview2/",
            Component::DirectX => "https://www.microsoft.com/en-us/download/details.aspx?id=8109",
        }
    }

    /// Component that covers a controller dependency id, if any.
    pub fn of_dependency(id: &str) -> Option<Component> {
        match id {
            "vcredist-x64" | "vcredist-x86" | "vcredist-arm64" => Some(Component::VisualCpp),
            "webview2" => Some(Component::WebView2),
            "directx-jun2010" | "directx-jun2010-x64" => Some(Component::DirectX),
            _ => None,
        }
    }

    /// Whether VMMate offers to download and install this component yet.
    ///
    /// WebView2 is not offered until its installer pin is approved.
    pub fn offered(self) -> bool {
        match self {
            Component::VisualCpp => true,
            Component::WebView2 => false,
            Component::DirectX => true,
        }
    }
}

/// Component that covers a controller dependency id, if any.
pub fn of_dependency(id: &str) -> Option<Component> {
    Component::of_dependency(id)
}

/// The person's recorded answer for a component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Agreed,
    NotNow,
}

impl Answer {
    fn as_str(self) -> &'static str {
        match self {
            Answer::Agreed => "agreed",
            Answer::NotNow => "not-now",
        }
    }

    fn parse(s: &str) -> Option<Answer> {
        match s {
            "agreed" => Some(Answer::Agreed),
            "not-now" => Some(Answer::NotNow),
            _ => None,
        }
    }
}

fn read_object(home: &Path) -> Option<Map<String, Value>> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(FILE))
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    f.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    match serde_json::from_slice::<Value>(&bytes).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn parse_entry(map: &Map<String, Value>, c: Component) -> Option<Answer> {
    let entry = map.get(c.id())?.as_object()?;
    if entry.get("terms")?.as_str()? != c.terms_url() {
        return None;
    }
    if entry.get("at_ms").is_some_and(|v| v.as_u64().is_none()) {
        return None;
    }
    let a = Answer::parse(entry.get("answer")?.as_str()?)?;
    if c == Component::DirectX && a == Answer::NotNow {
        return None;
    }
    Some(a)
}

/// Read the recorded answer for `c` in `home`. Missing, damaged, unknown, or recorded for another
/// terms URL returns `None` (fail closed).
pub fn answer(home: &Path, c: Component) -> Option<Answer> {
    let map = read_object(home)?;
    parse_entry(&map, c)
}

/// Read all valid recorded answers in `home`.
pub fn answers(home: &Path) -> BTreeMap<Component, Answer> {
    let mut out = BTreeMap::new();
    let Some(map) = read_object(home) else {
        return out;
    };
    for c in Component::ALL {
        if let Some(a) = parse_entry(&map, c) {
            out.insert(c, a);
        }
    }
    out
}

/// Whether the person has agreed to the current terms for `c` in `home`.
pub fn agreed(home: &Path, c: Component) -> bool {
    answer(home, c) == Some(Answer::Agreed)
}

/// Record the person's answer for `c` in `home`, keeping the other component's entry.
///
/// Only the menu-bar app calls this, from the person's own click.
pub fn record(home: &Path, c: Component, a: Answer, at_ms: u64) -> io::Result<()> {
    if c == Component::DirectX && a == Answer::NotNow {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "DirectX Not Now is recorded per game, not per component",
        ));
    }
    std::fs::create_dir_all(home)?;
    let mut map = match read_object(home) {
        Some(m) => m,
        None => {
            if std::fs::symlink_metadata(home.join(FILE)).is_ok() {
                crate::gamefile::set_aside(home, FILE, "not readable as answers")?;
            }
            Map::new()
        }
    };
    map.insert(
        c.id().to_string(),
        json!({
            "answer": a.as_str(),
            "terms": c.terms_url(),
            "at_ms": at_ms,
        }),
    );
    let bytes = serde_json::to_vec(&Value::Object(map)).map_err(io::Error::other)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = home.join(format!(".{FILE}.{}.{nanos}.{seq}.tmp", std::process::id()));
    let dest = home.join(FILE);
    let r = (|| -> io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Error message when `c` is not installed because the person has not agreed to Microsoft's terms
/// (or because VMMate cannot install it yet).
pub fn refusal(c: Component) -> String {
    if !c.offered() {
        return format!("{} isn't installed: VMMate can't install it yet.", c.name());
    }
    format!(
        "{} isn't installed: the person has to agree to Microsoft's license terms in the VMMate app first (menu bar, Microsoft Components…). Agents and the command line can't agree for them.",
        c.name()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn tmp_home(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vmmate-consent-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trip_per_component_and_mode_0600() {
        let home = tmp_home("roundtrip");
        assert_eq!(answer(&home, Component::VisualCpp), None);
        assert!(!agreed(&home, Component::VisualCpp));
        assert_eq!(answer(&home, Component::WebView2), None);

        record(&home, Component::VisualCpp, Answer::Agreed, 1000).unwrap();
        assert_eq!(answer(&home, Component::VisualCpp), Some(Answer::Agreed));
        assert!(agreed(&home, Component::VisualCpp));
        assert_eq!(answer(&home, Component::WebView2), None);

        let mode = std::fs::metadata(home.join(FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        record(&home, Component::WebView2, Answer::NotNow, 2000).unwrap();
        assert_eq!(answer(&home, Component::VisualCpp), Some(Answer::Agreed));
        assert_eq!(answer(&home, Component::WebView2), Some(Answer::NotNow));
        assert!(!agreed(&home, Component::WebView2));

        let all = answers(&home);
        assert_eq!(all.get(&Component::VisualCpp), Some(&Answer::Agreed));
        assert_eq!(all.get(&Component::WebView2), Some(&Answer::NotNow));

        record(&home, Component::WebView2, Answer::Agreed, 3000).unwrap();
        assert!(agreed(&home, Component::WebView2));
        assert!(agreed(&home, Component::VisualCpp));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_damaged_file_is_kept_and_never_read_as_agreed() {
        let home = tmp_home("damaged");
        let bad = br#"{"visual-cpp": {"answer": "agreed", "#;
        std::fs::write(home.join(FILE), bad).unwrap();
        assert!(answers(&home).is_empty());
        record(&home, Component::VisualCpp, Answer::NotNow, 1).unwrap();
        assert_eq!(answer(&home, Component::VisualCpp), Some(Answer::NotNow));
        assert!(!agreed(&home, Component::VisualCpp));
        let kept: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_name().to_string_lossy().contains(".damaged-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(kept[0].path()).unwrap(), bad);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn not_now_is_not_agreed() {
        let home = tmp_home("notnow");
        record(&home, Component::VisualCpp, Answer::NotNow, 123).unwrap();
        assert_eq!(answer(&home, Component::VisualCpp), Some(Answer::NotNow));
        assert!(!agreed(&home, Component::VisualCpp));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn other_terms_url_is_none() {
        let home = tmp_home("terms");
        std::fs::write(
            home.join(FILE),
            serde_json::to_vec(&json!({
                "visual-cpp": {
                    "answer": "agreed",
                    "terms": "https://example.com/old-terms/",
                    "at_ms": 1,
                },
                "webview2": {
                    "answer": "agreed",
                    "terms": Component::WebView2.terms_url(),
                    "at_ms": 2,
                },
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(answer(&home, Component::VisualCpp), None);
        assert!(!agreed(&home, Component::VisualCpp));
        assert_eq!(answer(&home, Component::WebView2), Some(Answer::Agreed));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn symlink_oversize_and_garbage_are_none() {
        let home = tmp_home("bad");
        let real = home.join("real.json");
        std::fs::write(
            &real,
            serde_json::to_vec(&json!({
                "visual-cpp": {
                    "answer": "agreed",
                    "terms": Component::VisualCpp.terms_url(),
                    "at_ms": 1,
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, home.join(FILE)).unwrap();
        assert_eq!(answer(&home, Component::VisualCpp), None);
        assert!(!agreed(&home, Component::VisualCpp));
        std::fs::remove_file(home.join(FILE)).unwrap();

        let big = format!(
            "{{\"visual-cpp\":{{\"answer\":\"agreed\",\"terms\":\"{}\",\"at_ms\":1}},\"pad\":\"{}\"}}",
            Component::VisualCpp.terms_url(),
            "a".repeat(MAX_BYTES as usize + 10)
        );
        std::fs::write(home.join(FILE), big).unwrap();
        assert_eq!(answer(&home, Component::VisualCpp), None);

        for garbage in [
            b"not json".as_slice(),
            b"[]".as_slice(),
            br#"{"visual-cpp": "agreed"}"#.as_slice(),
            br#"{"visual-cpp": {"answer": "yes", "terms": "https://visualstudio.microsoft.com/license-terms/vs2022-cruntime/", "at_ms": 1}}"#.as_slice(),
        ] {
            std::fs::write(home.join(FILE), garbage).unwrap();
            assert_eq!(answer(&home, Component::VisualCpp), None);
        }

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn of_dependency_maps_known_ids() {
        assert_eq!(of_dependency("vcredist-x64"), Some(Component::VisualCpp));
        assert_eq!(of_dependency("vcredist-x86"), Some(Component::VisualCpp));
        assert_eq!(of_dependency("vcredist-arm64"), Some(Component::VisualCpp));
        assert_eq!(of_dependency("webview2"), Some(Component::WebView2));
        assert_eq!(of_dependency("dotnet48"), None);
        assert_eq!(of_dependency("directx-jun2010"), Some(Component::DirectX));
        assert_eq!(
            of_dependency("directx-jun2010-x64"),
            Some(Component::DirectX)
        );
        assert_eq!(of_dependency(""), None);
        assert_eq!(Component::ALL.last(), Some(&Component::DirectX));
        for c in Component::ALL {
            assert_eq!(Component::from_id(c.id()), Some(c));
        }
        assert_eq!(Component::from_id("other"), None);
    }

    #[test]
    fn directx_component_and_not_now_refused() {
        let home = tmp_home("directx");
        assert_eq!(Component::DirectX.id(), "directx");
        assert_eq!(
            Component::DirectX.name(),
            "Microsoft DirectX Runtime (June 2010)"
        );
        assert!(Component::DirectX.offered());
        assert_eq!(
            Component::DirectX.terms_url(),
            "https://www.microsoft.com/en-us/download/details.aspx?id=8109"
        );
        assert!(refusal(Component::DirectX).contains("Microsoft Components…"));

        let err = record(&home, Component::DirectX, Answer::NotNow, 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!home.join(FILE).exists());
        assert_eq!(answer(&home, Component::DirectX), None);

        record(&home, Component::DirectX, Answer::Agreed, 2).unwrap();
        assert_eq!(answer(&home, Component::DirectX), Some(Answer::Agreed));
        assert!(agreed(&home, Component::DirectX));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn offered_and_refusal_reflect_availability() {
        assert!(Component::VisualCpp.offered());
        assert!(!Component::WebView2.offered());

        let vc = refusal(Component::VisualCpp);
        assert!(vc.contains("Microsoft Components…"), "{vc}");

        let wv = refusal(Component::WebView2);
        assert_eq!(
            wv,
            "Microsoft Edge WebView2 Runtime isn't installed: VMMate can't install it yet."
        );
        assert!(!wv.contains("menu"), "{wv}");
        assert!(!wv.contains("Microsoft Components"), "{wv}");
    }
}
