//! Menu trees as an agent reads them: `menus` returns `{label, id | items}` with Win32
//! labels ("Save &As...\tCtrl+Alt+S"). An agent wants "File > Save As..." and its
//! shortcut, a search over a 45 KB tree (Notepad++) without reading all of it, and to
//! invoke an item by that path instead of copying command ids. Pure over the JSON.

use serde_json::{Value, json};

/// A label as shown on screen, and its shortcut: `&` mnemonics dropped (`&&` is a literal
/// `&`), the accelerator after a tab split off.
pub fn display(label: &str) -> (String, Option<String>) {
    let (text, shortcut) = match label.split_once('\t') {
        Some((t, s)) => (t, Some(s.trim().to_string()).filter(|s| !s.is_empty())),
        None => (label, None),
    };
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            if chars.peek() == Some(&'&') {
                out.push('&');
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    (out.trim().to_string(), shortcut)
}

/// Comparison key for a path segment: display text, lowercase, every `&` and trailing
/// "..." / "…" dropped, spaces collapsed, so "save as" matches "Save &As..." and
/// "Cut & Paste" matches "Cut && Paste".
fn key(s: &str) -> String {
    let (t, _) = display(s);
    let t = t.replace('&', " ");
    let t = t.trim().trim_end_matches("...").trim_end_matches('…');
    t.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_separator(item: &Value) -> bool {
    item["separator"].as_bool().unwrap_or(false) || item["label"].as_str().unwrap_or("").is_empty()
}

/// Every command item whose path or shortcut contains `filter` (case-insensitive), flat:
/// `{path: "Edit > Convert Case to > UPPERCASE", id, shortcut?, disabled?, checked?}`.
pub fn search(tree: &Value, filter: &str) -> Vec<Value> {
    fn walk(items: &Value, prefix: &str, want: &str, out: &mut Vec<Value>) {
        for it in items.as_array().into_iter().flatten() {
            if is_separator(it) {
                continue;
            }
            let (text, shortcut) = display(it["label"].as_str().unwrap_or(""));
            let path = if prefix.is_empty() {
                text
            } else {
                format!("{prefix} > {text}")
            };
            if it.get("items").is_some() {
                walk(&it["items"], &path, want, out);
                continue;
            }
            let hay = format!("{} {}", path, shortcut.as_deref().unwrap_or("")).to_lowercase();
            if hay.contains(want) {
                let mut m = json!({"path": path, "id": it["id"]});
                if let Some(s) = shortcut {
                    m["shortcut"] = json!(s);
                }
                for f in ["disabled", "checked"] {
                    if it[f].as_bool() == Some(true) {
                        m[f] = json!(true);
                    }
                }
                out.push(m);
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, "", &filter.trim().to_lowercase(), &mut out);
    out
}

/// A menu command found by its path.
#[derive(Debug, PartialEq, Eq)]
pub struct Resolved {
    pub id: i64,
    /// The path as the menu shows it ("File > Save As...").
    pub path: String,
    /// Greyed when the menu was read. Not refused: many apps only update item states
    /// when the menu opens (WM_INITMENUPOPUP), so the flag can be stale.
    pub disabled: bool,
}

/// The command at `path` ("File > Save As", segments split on '>', matched like `key`:
/// exactly, else as the one item that starts with the segment). Errors say what the
/// level offers instead, so the agent can correct the path without the whole tree.
pub fn resolve(tree: &Value, path: &str) -> Result<Resolved, String> {
    let segments: Vec<&str> = path
        .split('>')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return Err("empty menu path; write it like \"File > Save As\"".into());
    }
    let mut level = tree;
    let mut shown: Vec<String> = Vec::new();
    for (n, seg) in segments.iter().enumerate() {
        let want = key(seg);
        let items: Vec<&Value> = level
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| !is_separator(i))
            .collect();
        let exact: Vec<&&Value> = items
            .iter()
            .filter(|i| key(i["label"].as_str().unwrap_or("")) == want)
            .collect();
        let hits = if exact.is_empty() {
            items
                .iter()
                .filter(|i| key(i["label"].as_str().unwrap_or("")).starts_with(&want))
                .collect()
        } else {
            exact
        };
        let labels = || {
            items
                .iter()
                .map(|i| format!("{:?}", display(i["label"].as_str().unwrap_or("")).0))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let where_ = if shown.is_empty() {
            "the menu bar".to_string()
        } else {
            format!("{:?}", shown.join(" > "))
        };
        let item = match hits.as_slice() {
            [one] => **one,
            [] => return Err(format!("no item {seg:?} in {where_}; it has: {}", labels())),
            _ => {
                return Err(format!(
                    "{seg:?} is ambiguous in {where_}; it has: {}",
                    labels()
                ));
            }
        };
        shown.push(display(item["label"].as_str().unwrap_or("")).0);
        let last = n + 1 == segments.len();
        match (item.get("items"), last) {
            (Some(sub), false) => level = sub,
            (Some(sub), true) => {
                let inner: Vec<String> = sub
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|i| !is_separator(i))
                    .map(|i| format!("{:?}", display(i["label"].as_str().unwrap_or("")).0))
                    .collect();
                return Err(format!(
                    "{:?} is a submenu; add one of: {}",
                    shown.join(" > "),
                    inner.join(", ")
                ));
            }
            (None, false) => {
                return Err(format!(
                    "{:?} is a command, not a submenu",
                    shown.join(" > ")
                ));
            }
            (None, true) => {
                let id = item["id"]
                    .as_i64()
                    .ok_or_else(|| format!("{:?} has no command id", shown.join(" > ")))?;
                return Ok(Resolved {
                    id,
                    path: shown.join(" > "),
                    disabled: item["disabled"].as_bool() == Some(true),
                });
            }
        }
    }
    unreachable!("the loop returns on the last segment")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Value {
        json!([
            {"label": "&File", "items": [
                {"label": "&Save\tCtrl+S", "id": 41006},
                {"label": "Save &As...\tCtrl+Alt+S", "id": 41008},
                {"label": "", "id": 0, "separator": true},
                {"label": "Save a Copy As...", "id": 41009, "disabled": true},
                {"label": "E&xit", "id": 41011}
            ]},
            {"label": "&Edit", "items": [
                {"label": "Con&vert Case to", "items": [
                    {"label": "&UPPERCASE\tCtrl+Shift+U", "id": 42016},
                    {"label": "&lowercase\tCtrl+U", "id": 42017, "checked": true}
                ]},
                {"label": "Cut && Paste", "id": 42099}
            ]}
        ])
    }

    #[test]
    fn display_drops_mnemonics_and_splits_shortcut() {
        assert_eq!(
            display("Save &As...\tCtrl+Alt+S"),
            ("Save As...".into(), Some("Ctrl+Alt+S".into()))
        );
        assert_eq!(display("Cut && Paste"), ("Cut & Paste".into(), None));
        assert_eq!(display("&Exit\t"), ("Exit".into(), None));
    }

    #[test]
    fn search_is_flat_with_paths_and_shortcuts() {
        let m = search(&tree(), "case");
        assert_eq!(m.len(), 2);
        assert_eq!(m[0]["path"], "Edit > Convert Case to > UPPERCASE");
        assert_eq!(m[0]["id"], 42016);
        assert_eq!(m[0]["shortcut"], "Ctrl+Shift+U");
        assert_eq!(m[1]["checked"], true);
        // by shortcut, and separators never match
        assert_eq!(search(&tree(), "ctrl+s")[0]["id"], 41006);
        assert!(search(&tree(), "").iter().all(|m| m["id"] != 0));
        assert_eq!(search(&tree(), "copy")[0]["disabled"], true);
    }

    #[test]
    fn resolve_matches_like_a_person_reads_the_menu() {
        assert_eq!(
            resolve(&tree(), "File > Save As").unwrap(),
            Resolved {
                id: 41008,
                path: "File > Save As...".into(),
                disabled: false
            }
        );
        assert_eq!(resolve(&tree(), "file>save").unwrap().id, 41006); // exact beats prefix
        assert_eq!(
            resolve(&tree(), "Edit > Convert > UPPER").unwrap().id,
            42016
        );
        assert_eq!(resolve(&tree(), "Edit > Cut & Paste").unwrap().id, 42099);
        // greyed items resolve (the state may be stale) and say so
        let r = resolve(&tree(), "File > Save a Copy As").unwrap();
        assert!(r.disabled && r.id == 41009);
    }

    #[test]
    fn resolve_errors_say_what_is_there() {
        let e = resolve(&tree(), "File > Print").unwrap_err();
        assert!(
            e.contains("no item \"Print\" in \"File\"") && e.contains("\"Save As...\""),
            "{e}"
        );
        let e = resolve(&tree(), "Edit > Convert Case to").unwrap_err();
        assert!(
            e.contains("is a submenu") && e.contains("\"UPPERCASE\""),
            "{e}"
        );
        let e = resolve(&tree(), "Save").unwrap_err();
        assert!(e.contains("the menu bar") && e.contains("\"File\""), "{e}");
        assert!(resolve(&tree(), " > ").is_err());
        assert!(
            resolve(&tree(), "File > Save > More")
                .unwrap_err()
                .contains("not a submenu")
        );
    }
}
