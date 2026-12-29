//! Find input controls by their visible label, the way a person reads a form: the
//! field on the same row to the right of "Output level", or the checkbox whose own
//! text is "Enable level monitor". Pure over `controls` output, so it is unit-tested
//! on recorded data and works for any Win32 toolkit (standard dialogs, Delphi VCL).

use serde_json::{Value, json};

fn rect(c: &Value) -> Option<[i64; 4]> {
    let r = c["rect"].as_array()?;
    let v: Vec<i64> = r.iter().filter_map(Value::as_i64).collect();
    (v.len() == 4).then(|| [v[0], v[1], v[2], v[3]])
}

fn norm(s: &str) -> String {
    s.replace('&', "").trim().to_lowercase()
}

fn is_input(class: &str) -> bool {
    let c = class.to_lowercase();
    !c.contains("label")
        && !c.contains("static")
        && [
            "edit", "combo", "check", "radio", "button", "spin", "updown", "list", "trackbar",
        ]
        .iter()
        .any(|k| c.contains(k))
}

/// The texts `find` can match on, for an agent whose label found nothing: visible
/// controls with text, distinct, in window order, at most `max`.
pub fn visible_labels(controls: &[Value], max: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in controls {
        if !c["visible"].as_bool().unwrap_or(true) {
            continue;
        }
        let t = c["title"].as_str().unwrap_or("").replace('&', "");
        let t = t.trim();
        if t.is_empty() || t.chars().count() > 80 || out.iter().any(|o| o == t) {
            continue;
        }
        out.push(t.to_string());
        if out.len() == max {
            break;
        }
    }
    out
}

/// Matches for `label` (case-insensitive substring of the control text, `&` ignored):
/// inputs whose own text matches, then for each matching label the nearest input on
/// its row to the right (or, failing that, directly below it).
pub fn by_label(controls: &[Value], label: &str) -> Vec<Value> {
    let want = norm(label);
    if want.is_empty() {
        return vec![];
    }
    let visible: Vec<&Value> = controls
        .iter()
        .filter(|c| c["visible"].as_bool().unwrap_or(true))
        .collect();
    let text = |c: &Value| norm(c["title"].as_str().unwrap_or(""));
    let mut out = Vec::new();
    for c in &visible {
        if !text(c).contains(&want) {
            continue;
        }
        let class = c["class"].as_str().unwrap_or("");
        if is_input(class) {
            out.push(json!({"match": "own_text", "label": c["title"], "field": c}));
            continue;
        }
        let Some(l) = rect(c) else { continue };
        let (l_top, l_bottom, l_right) = (l[1], l[3], l[2]);
        let right = visible
            .iter()
            .filter(|f| is_input(f["class"].as_str().unwrap_or("")))
            .filter_map(|f| {
                let r = rect(f)?;
                // Same row: the field overlaps at least half the label's height vertically.
                let overlap = r[3].min(l_bottom) - r[1].max(l_top) >= (l_bottom - l_top).max(2) / 2;
                (overlap && r[0] >= l_right - 6).then_some((r[0] - l_right, *f))
            })
            .min_by_key(|(d, _)| *d);
        let below = || {
            visible
                .iter()
                .filter(|f| is_input(f["class"].as_str().unwrap_or("")))
                .filter_map(|f| {
                    let r = rect(f)?;
                    let x_overlap = r[0] < l[2] && l[0] < r[2];
                    (x_overlap && r[1] >= l_bottom - 2).then_some((r[1] - l_bottom, *f))
                })
                .min_by_key(|(d, _)| *d)
        };
        if let Some((_, f)) = right.or_else(below) {
            out.push(json!({"match": "label_row", "label": c["title"], "label_hwnd": c["hwnd"], "field": f}));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Multi-row settings form layout.
    fn sample_form() -> Vec<Value> {
        let c = |hwnd: i64, class: &str, title: &str, r: [i64; 4]| json!({"hwnd": hwnd, "class": class, "title": title, "rect": r, "visible": true});
        vec![
            c(66260, "TCustomEdit", "1.00", [931, 628, 972, 649]),
            c(66258, "TCustomLabel", "Gain factor", [760, 631, 846, 648]),
            c(66256, "TCustomLabel", "dB", [976, 608, 993, 625]),
            c(66254, "TCustomEdit", "213", [931, 605, 972, 626]),
            c(66252, "TCustomLabel", "Output level", [760, 608, 840, 625]),
            c(66248, "TCustomEdit", "95.0", [931, 582, 972, 603]),
            c(
                66246,
                "TCustomLabel",
                "Target level when cycle finished",
                [760, 585, 929, 602],
            ),
            c(
                66244,
                "TCheckBox",
                "Enable level monitor",
                [752, 565, 881, 582],
            ),
            c(
                66236,
                "TCustomLabel",
                "Channel 1 input limit",
                [752, 456, 858, 473],
            ),
            c(66234, "TCustomEdit", "16.0", [860, 487, 901, 508]),
            c(66232, "TCustomEdit", "12.0", [860, 453, 901, 474]),
            c(
                197298,
                "TCustomCheckBox",
                "Override enabled",
                [925, 455, 1038, 472],
            ),
            c(
                131760,
                "TCustomLabel",
                "Channel 2 input limit",
                [752, 490, 858, 507],
            ),
        ]
    }

    #[test]
    fn finds_the_field_right_of_its_label() {
        let m = by_label(&sample_form(), "output level");
        assert_eq!(m.len(), 1);
        assert_eq!(m[0]["field"]["hwnd"], 66254);
        assert_eq!(m[0]["match"], "label_row");
        assert_eq!(
            by_label(&sample_form(), "Channel 1 input")[0]["field"]["hwnd"],
            66232
        );
        assert_eq!(
            by_label(&sample_form(), "channel 2 INPUT")[0]["field"]["hwnd"],
            66234
        );
        assert_eq!(
            by_label(&sample_form(), "Gain factor")[0]["field"]["hwnd"],
            66260
        );
    }

    #[test]
    fn checkbox_matches_its_own_text() {
        let m = by_label(&sample_form(), "Enable level monitor");
        assert_eq!(m[0]["match"], "own_text");
        assert_eq!(m[0]["field"]["hwnd"], 66244);
    }

    #[test]
    fn unit_labels_and_unknown_text_find_nothing_wrong() {
        assert!(by_label(&sample_form(), "no such label").is_empty());
        assert!(by_label(&sample_form(), "").is_empty());
        // "dB" is a unit label right of the field; nothing input-like is to its right.
        assert!(by_label(&sample_form(), "dB").is_empty());
    }

    #[test]
    fn field_below_label_when_nothing_on_the_row() {
        let c = vec![
            json!({"hwnd": 1, "class": "Static", "title": "&Name:", "rect": [10, 10, 80, 26], "visible": true}),
            json!({"hwnd": 2, "class": "Edit", "title": "", "rect": [10, 30, 200, 50], "visible": true}),
        ];
        assert_eq!(by_label(&c, "name")[0]["field"]["hwnd"], 2);
    }

    #[test]
    fn visible_labels_are_distinct_texts_of_visible_controls() {
        let c = vec![
            json!({"title": "&Name:", "visible": true}),
            json!({"title": "", "visible": true}),
            json!({"title": "Hidden", "visible": false}),
            json!({"title": "Name:", "visible": true}),
            json!({"title": "OK", "visible": true}),
            json!({"title": "Cancel", "visible": true}),
        ];
        assert_eq!(visible_labels(&c, 10), vec!["Name:", "OK", "Cancel"]);
        assert_eq!(visible_labels(&c, 2), vec!["Name:", "OK"]);
    }
}
