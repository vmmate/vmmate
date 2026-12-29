//! Repository-wide switch registry invariant tests (docs/designs/switch-registry.md).
//!
//! Enforces:
//! (a) No raw literal reads of registered switches outside `crates/vmmate-switches`, and no
//!     `use vmmate_switches` imports or renames (readers use fully qualified
//!     `vmmate_switches::<IDENT>` so `scripts/switch-plumbing.py` tracks engine-side reads).
//! (b) Multi-crate ratchet (`KNOWN_SPLIT`): every `VMMATE_` suffix read in 2+ crates
//!     must either be registered in `vmmate_switches::ALL` or listed in `KNOWN_SPLIT`; stale
//!     `KNOWN_SPLIT` entries fail the test.
//! (c) `docs/release/all-on-switches.md` parity: every registered `Default::On` / `Default::Off`
//!     switch with a table row matches its column's default (`on` / `off`).
//! (d) Wine C reader parity: every `getenv`/`GetEnvironmentVariable[AW]?` hit in `engine/**`
//!     for a registered switch agrees with `Switch::c_reader`, and every `c_reader = true` switch
//!     is explicitly exported in `crates/vmmate/src/policy.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use vmmate_switches::{ALL, Default as SwitchDefault, Switch};

const XT: &str = "crates/vmmate-xtajit/src/lib.rs";
const WOW: &str = "crates/vmmate-xtajit/src/wow.rs";
const CS: &str = "crates/vmmate-d3d-ndll/src/ctx/cs.rs";
const TBL: &str = "crates/vmmate-d3d-ndll/src/table.rs";
const NT: &str = "crates/vmmate-nt/src/config.rs";
const RT: &str = "crates/vmmate/src/runtime.rs";

/// Exact `(rel_path, trimmed_line)` sites for local-reader switches reconciled in metadata only.
/// Consumed once each in check (a); duplicate, unexpected, changed-call, or stale entries fail.
const LOCAL_SITES: &[(&str, &str)] = &[
    (
        XT,
        r#"cfg.unit_flags2 = on_unless_0("VMMATE_X86_UNIT_FLAGS2");"#,
    ),
    (
        XT,
        r#"cfg.unit_heat = unit_heat_from(std::env::var("VMMATE_X86_UNIT_HEAT").ok().as_deref());"#,
    ),
    (
        XT,
        r#"std::env::var("VMMATE_X86_CARRIER_REC").unwrap_or_else(|_| "unset".into()),"#,
    ),
    (
        XT,
        r#"j.set_tc_tierup(std::env::var("VMMATE_X86_TC_TIERUP").as_deref() != Ok("0"));"#,
    ),
    (
        XT,
        r#"nan_defer: std::env::var("VMMATE_X86_NAN_DEFER").as_deref() != Ok("0"),"#,
    ),
    (
        XT,
        r#"inline_ec: std::env::var("VMMATE_X86_INLINE_EC").as_deref() != Ok("0"),"#,
    ),
    (
        XT,
        r#"direct_native: std::env::var("VMMATE_X86_NDLL_DIRECT").as_deref() != Ok("0"),"#,
    ),
    (
        XT,
        r#"direct_continue: std::env::var("VMMATE_X86_NDLL_DIRECT_CONT").as_deref() != Ok("0"),"#,
    ),
    (
        XT,
        r#"x64_heap: std::env::var("VMMATE_X86_X64_HEAP").as_deref() != Ok("0"),"#,
    ),
    (
        XT,
        r#"pause_isb: match std::env::var("VMMATE_X86_PAUSE_ISB") {"#,
    ),
    (
        XT,
        r#"rdtsc_plain: on_unless_0("VMMATE_X86_RDTSC_PLAIN") && on_unless_0("VMMATE_X86_FENCE_LITE"),"#,
    ),
    (XT, r#"mmx_loop: on_unless_0("VMMATE_X86_MMXLOOP"),"#),
    (XT, r#"vra: on_unless_0("VMMATE_X86_VRA"),"#),
    (XT, r#"carrier_rec: on_unless_0("VMMATE_X86_CARRIER_REC"),"#),
    (XT, r#"bcond_exact: on_unless_0("VMMATE_X86_BCOND_EXACT"),"#),
    (XT, r#"ret_hoist: on_unless_0("VMMATE_X86_RET_HOIST"),"#),
    (XT, r#"stub_mat: on_unless_0("VMMATE_X86_STUB_MAT"),"#),
    (XT, r#"leaf_poll: on_unless_0("VMMATE_X86_LEAF_POLL"),"#),
    (
        XT,
        r#"ic_miss_trim: on_unless_0("VMMATE_X86_IC_MISS_TRIM"),"#,
    ),
    (XT, r#"ic_callinl: on_unless_0("VMMATE_X86_IC_CALLINL"),"#),
    (
        XT,
        r#"std::env::var("VMMATE_X86_IC_CALLINL_DEOPT").ok().as_deref(),"#,
    ),
    (
        WOW,
        r#"std::env::var("VMMATE_X86_CARRIER_REC").unwrap_or_else(|_| "unset".into()),"#,
    ),
    (
        CS,
        r#"let mode = spin_from(std::env::var("VMMATE_D3D_CS_SPIN").ok().as_deref());"#,
    ),
    (CS, r#"let us = std::env::var("VMMATE_D3D_CS_SPIN_US")"#),
    (
        CS,
        r#"*S.get_or_init(|| wake1_from(std::env::var("VMMATE_D3D_CS_WAKE1").ok().as_deref()))"#,
    ),
    (
        TBL,
        r#"*S.get_or_init(|| park_from(std::env::var("VMMATE_D3D_CS_PARK").ok().as_deref()))"#,
    ),
    (NT, r#"c.render_qos = !off(get("VMMATE_RENDER_QOS"));"#),
    (RT, r#""VMMATE_D3D_CS_WAKE1","#),
    (RT, r#""VMMATE_D3D_CS_PARK","#),
    (RT, r#""VMMATE_D3D_CS_SPIN","#),
    (RT, r#""VMMATE_D3D_CS_SPIN_US","#),
];

/// Expected first ASCII word in `docs/release/all-on-switches.md` for direct-spelling `Value` rows.
const DIRECT_VALUE_DOC: &[(&str, &str)] = &[
    ("X86_UNIT_HEAT", "16"),
    ("X86_PAUSE_ISB", "on"),
    ("X86_IC_CALLINL_DEOPT", "64"),
    ("D3D_CS_SPIN", "short"),
    ("D3D_CS_SPIN_US", "4"),
    ("RENDER_QOS", "on"),
];

/// Non-reader literal sites allowed for registered switches: `(rel_path, literal, reason)`.
/// Every entry must match at least one site (stale entries fail check (a)).
const ALLOW_LITERAL: &[(&str, &str, &str)] = &[
    (
        "crates/vmmate/src/runtime.rs",
        "VMMATE_PRESENT_INPROC",
        "controller D3D_DIGIT_SWITCHES forwarding table (non-reader)",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "VMMATE_GAMMA",
        "controller D3D_DIGIT_SWITCHES forwarding table (non-reader)",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "VMMATE_DXGI_BUDGET_LIVE",
        "controller D3D_DIGIT_SWITCHES forwarding table (non-reader)",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "VMMATE_GL_FEEDBACK",
        "controller D3D_DIGIT_SWITCHES forwarding table (non-reader)",
    ),
];

/// Unregistered switches still read in 2+ crates: `(suffix, owner, reason)`.
/// Shrinking ratchet: any unlisted split OR any stale entry (< 2 crates or now in `ALL`) fails.
const KNOWN_SPLIT: &[(&str, &str, &str)] = &[
    (
        "AUDIO",
        "known gap, may only shrink",
        "audio backend toggle in LGPL audio crates",
    ),
    (
        "AUDIO_LOWLAT",
        "known gap, may only shrink",
        "vmmate-dsound reads via GetEnvironmentVariableW under PE load-exclusive budget (scripts/check-build-flags.py)",
    ),
    (
        "BOOT_DESKTOP",
        "known gap, may only shrink",
        "desktop boot path in controller and svchost",
    ),
    (
        "BUILD_MODULE",
        "known gap, may only shrink",
        "build.rs-only module build selector",
    ),
    (
        "D3D11_CAPS",
        "known gap, may only shrink",
        "D3D11 caps Mode enum",
    ),
    (
        "D3D11_DEFERRED_PAR",
        "known gap, may only shrink",
        "deferred context parallel mode value",
    ),
    (
        "D3D11_GPU_INDIRECT",
        "known gap, may only shrink",
        "multi-mode D3D11 indirect draw selector",
    ),
    (
        "D3D12_CAPS",
        "known gap, may only shrink",
        "D3D12 caps Mode enum",
    ),
    (
        "D3D12_MTL4",
        "known gap, may only shrink",
        "Metal 4 native D3D12 path",
    ),
    (
        "D3D12_PIPELINE_LIBRARY",
        "known gap, may only shrink",
        "D3D12 pipeline library path",
    ),
    (
        "D3D12_PSOLIB_KEY",
        "known gap, may only shrink",
        "D3D12 pipeline library HMAC key",
    ),
    (
        "D3D12_RASTER",
        "known gap, may only shrink",
        "D3D12 rasterizer order views",
    ),
    (
        "D3D12_TILED",
        "known gap, may only shrink",
        "D3D12 tiled resources switch",
    ),
    (
        "D3D9_NATIVE",
        "known gap, may only shrink",
        "D3D9 native WoW64 front switch",
    ),
    (
        "D3D9_TRACE",
        "known gap, may only shrink",
        "D3D9 diagnostic trace switch",
    ),
    (
        "D3D_A8_R8",
        "known gap, may only shrink",
        "D3D A8/R8 format switch",
    ),
    (
        "D3D_HOTPATCH",
        "a test program reads it",
        "test program vmmate-fixture reads the D3D DLLs' switch to know which result to expect",
    ),
    (
        "D3D_PROFILE",
        "known gap, may only shrink",
        "D3D profiler output path/mode",
    ),
    (
        "D3D_READAHEAD",
        "known gap, may only shrink",
        "D3D dynamic map readahead mode",
    ),
    (
        "D3D_VIEW_GUARD",
        "known gap, may only shrink",
        "D3D view lifetime guard switch",
    ),
    (
        "D3D_WOW64_NATIVE",
        "known gap, may only shrink",
        "no_std vmmate-d3d-w64abi reader",
    ),
    (
        "EGRESS",
        "known gap, may only shrink",
        "no_std vmmate-ntmem network egress switch",
    ),
    (
        "GPU",
        "known gap, may only shrink",
        "GPU identity override value",
    ),
    (
        "GPU_KICK_ASYNC",
        "known gap, may only shrink",
        "async GPU kick switch",
    ),
    (
        "GPU_OCCLUSION",
        "known gap, may only shrink",
        "multi-mode GPU occlusion query switch",
    ),
    (
        "GPU_PROFILE",
        "known gap, may only shrink",
        "GPU profiler switch",
    ),
    (
        "HIVE_SNAPSHOT",
        "known gap, may only shrink",
        "no_std vmmate-server hive snapshot switch",
    ),
    (
        "HOME",
        "known gap, may only shrink",
        "product data home path",
    ),
    (
        "HOSTNAME",
        "known gap, may only shrink",
        "no_std vmmate-ntmem hostname value",
    ),
    (
        "LOCK_GPU_TESTS",
        "known gap, may only shrink",
        "host gpu-tests lock toggle",
    ),
    (
        "MATH_SAFE",
        "known gap, may only shrink",
        "shader IEEE math-safe mode",
    ),
    (
        "NETNS",
        "known gap, may only shrink",
        "no_std vmmate-ntmem network namespace switch",
    ),
    (
        "PAGE_4K",
        "known gap, may only shrink",
        "4K guest page mode switch",
    ),
    (
        "PRESENTED",
        "known gap, may only shrink",
        "set by the controller, not a switch: read by the LGPL display library and vmmate-desktop",
    ),
    (
        "PRESENT_CAP",
        "known gap, may only shrink",
        "present-wait cap mode",
    ),
    (
        "PRESENT_FILTER",
        "known gap, may only shrink",
        "present scaling filter mode",
    ),
    (
        "PRESENT_WHY",
        "known gap, may only shrink",
        "present diagnostics coupled to bstats",
    ),
    (
        "RING_SPACE_WAIT",
        "known gap, may only shrink",
        "ring reserve wait switch",
    ),
    (
        "SCREEN",
        "known gap, may only shrink",
        "display geometry/refresh string",
    ),
    (
        "SHADER_REPLAY",
        "known gap, may only shrink",
        "shader replay capture path",
    ),
    (
        "SHADER_REPLAY_RUN",
        "known gap, may only shrink",
        "shader replay run id",
    ),
    (
        "STATS_LINE",
        "known gap, may only shrink",
        "stats line interval seconds",
    ),
    (
        "UPSCALE",
        "known gap, may only shrink",
        "upscaler mode value",
    ),
    (
        "UPSCALE_FRONTENDS",
        "known gap, may only shrink",
        "the controller reads its own kill switch and sets the variable the upscaler reads",
    ),
    (
        "UPSCALE_NGX",
        "known gap, may only shrink",
        "NGX/DLSS upscale switch",
    ),
    (
        "UPSCALE_SCALE",
        "known gap, may only shrink",
        "upscale factor value",
    ),
    (
        "URL_BROKER",
        "known gap, may only shrink",
        "URL broker switch",
    ),
    (
        "VIRTUAL_ADAPTER",
        "known gap, may only shrink",
        "no_std vmmate-ntmem virtual adapter switch",
    ),
    (
        "VSYNC",
        "known gap, may only shrink",
        "vsync pacing Mode enum",
    ),
    (
        "WIC_IMAGEIO_TRACE",
        "known gap, may only shrink",
        "ImageIO JPEG diagnostic trace",
    ),
    (
        "WINE_APP",
        "known gap, may only shrink",
        "engine app bundle path",
    ),
    (
        "X86_HELPER_PROFILE",
        "known gap, may only shrink",
        "x86 helper profiler mode",
    ),
    (
        "X86_NDLL_D3D_LIB",
        "known gap, may only shrink",
        "no_std vmmate-d3d-w64abi provider path",
    ),
    (
        "X86_SIGCHAIN",
        "known gap, may only shrink",
        "non-TIER3 x86 signal-chaining switch",
    ),
    (
        "X86_TC",
        "known gap, may only shrink",
        "code cache mode; the controller grants the operator's test folder from it",
    ),
    (
        "X86_TC_DIR",
        "known gap, may only shrink",
        "code cache test folder; the controller grants and clears it",
    ),
    (
        "X86_TC_KEY",
        "known gap, may only shrink",
        "translation cache HMAC key",
    ),
    (
        "X86_TRACE",
        "known gap, may only shrink",
        "non-TIER3 x86 diagnostic trace",
    ),
    (
        "X86_WALLPROF",
        "known gap, may only shrink",
        "non-TIER3 x86 wall-clock profiler",
    ),
];

fn workspace_root() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("resolve workspace root");
    // LGPL engine source drop (scripts/engine-source-drop.sh) omits own crates and docs/.
    if root.join("ENGINE-CRATES").exists() {
        return None;
    }
    assert!(
        root.join("docs/release/all-on-switches.md").is_file(),
        "expected docs/release/all-on-switches.md at {}",
        root.display()
    );
    assert!(
        root.join("crates/vmmate").is_dir(),
        "expected crates/vmmate at {}",
        root.display()
    );
    Some(root)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_switch_byte(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
}

/// If `bytes[i..]` starts a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`),
/// returns `Some((content_start, content_end, after_end))`.
fn match_raw_string(bytes: &[u8], i: usize) -> Option<(usize, usize, usize)> {
    let n = bytes.len();
    if i > 0 && is_ident_byte(bytes[i - 1]) {
        return None;
    }
    let prefix_len = if bytes[i] == b'r' {
        1
    } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < n && bytes[i + 1] == b'r' {
        2
    } else {
        return None;
    };
    let mut j = i + prefix_len;
    let mut hashes = 0usize;
    while j < n && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= n || bytes[j] != b'"' {
        return None;
    }
    let content_start = j + 1;
    let mut k = content_start;
    while k < n {
        if bytes[k] == b'"' {
            let mut h = 0usize;
            while h < hashes && k + 1 + h < n && bytes[k + 1 + h] == b'#' {
                h += 1;
            }
            if h == hashes {
                return Some((content_start, k, k + 1 + hashes));
            }
        }
        k += 1;
    }
    Some((content_start, n, n))
}

/// Returns index right after a plain string literal starting at `bytes[i] == b'"'`.
fn skip_plain_string(bytes: &[u8], i: usize) -> usize {
    let n = bytes.len();
    let mut j = i + 1;
    while j < n {
        if bytes[j] == b'\\' {
            j = (j + 2).min(n);
            continue;
        }
        if bytes[j] == b'"' {
            return j + 1;
        }
        j += 1;
    }
    n
}

/// If `src[i..]` starts a Rust char or byte-char literal (`'a'`, `'\''`, `'\u{1234}'`), returns
/// the index right after the closing `'`. Lifetimes (`'a`, `'static`) return `None`.
fn match_char_literal(src: &str, i: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    if bytes[i] != b'\'' || i + 2 >= n {
        return None;
    }
    if bytes[i + 1] == b'\\' {
        let mut j = i + 2;
        if j >= n {
            return None;
        }
        match bytes[j] {
            b'x' => j += 3,
            b'u' if j + 1 < n && bytes[j + 1] == b'{' => {
                j += 2;
                while j < n && bytes[j] != b'}' {
                    j += 1;
                }
                if j >= n {
                    return None;
                }
                j += 1;
            }
            _ => j += 1,
        }
        if j < n && bytes[j] == b'\'' {
            return Some(j + 1);
        }
        return None;
    }
    let ch = src[i + 1..].chars().next()?;
    let end = i + 1 + ch.len_utf8();
    if end < n && bytes[end] == b'\'' {
        Some(end + 1)
    } else {
        None
    }
}

/// Strip `//` line comments and nested `/* ... */` block comments from Rust source while
/// preserving string literals (`".."`, `r#".."#`, `b".."`, `c".."`, `cr#".."#`) and line numbers.
fn strip_rust_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < n && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            continue;
        }
        if let Some((_, _, end)) = match_raw_string(bytes, i) {
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'"' {
            let end = skip_plain_string(bytes, i);
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'\''
            && let Some(end) = match_char_literal(src, i)
        {
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        let ch = src[i..].chars().next().expect("valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Advance past a balanced delimiter (`[...]`, `(...)`, `{...}`) starting at the byte right after
/// `open`, respecting strings, raw strings, and char literals.
fn skip_balanced(src: &str, mut i: usize, open: u8, close: u8) -> usize {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut depth = 1usize;
    while i < n && depth > 0 {
        if let Some((_, _, end)) = match_raw_string(bytes, i) {
            i = end;
            continue;
        }
        if bytes[i] == b'"' {
            i = skip_plain_string(bytes, i);
            continue;
        }
        if bytes[i] == b'\''
            && let Some(end) = match_char_literal(src, i)
        {
            i = end;
            continue;
        }
        if bytes[i] == open {
            depth += 1;
        } else if bytes[i] == close {
            depth -= 1;
        }
        i += 1;
    }
    i
}

/// True iff the inner text of `#[...]` is `cfg(test)` or `cfg(all(..., test, ...))`.
fn is_cfg_test_attr(inner: &str) -> bool {
    let s = inner.trim();
    let Some(rest) = s.strip_prefix("cfg") else {
        return false;
    };
    let rest = rest.trim();
    let Some(inner_cfg) = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) else {
        return false;
    };
    let inner_cfg = inner_cfg.trim();
    if inner_cfg == "test" {
        return true;
    }
    let Some(all_rest) = inner_cfg.strip_prefix("all") else {
        return false;
    };
    let all_rest = all_rest.trim();
    let Some(preds) = all_rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) else {
        return false;
    };
    // Split `preds` on top-level commas.
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, b) in preds.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if preds[start..idx].trim() == "test" {
                    return true;
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    preds[start..].trim() == "test"
}

/// Remove `#[cfg(test)]` and `#[cfg(all(test, ...))]` items from comment-stripped Rust source,
/// preserving exact line numbers (replacing dropped spans with their newline count).
fn drop_test_items(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if let Some((_, _, end)) = match_raw_string(bytes, i) {
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'"' {
            let end = skip_plain_string(bytes, i);
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'\''
            && let Some(end) = match_char_literal(src, i)
        {
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        if i + 1 < n && bytes[i] == b'#' && bytes[i + 1] == b'[' {
            let attr_end = skip_balanced(src, i + 2, b'[', b']');
            let attr_inner = if attr_end > i + 2 {
                &src[i + 2..attr_end - 1]
            } else {
                ""
            };
            if is_cfg_test_attr(attr_inner) {
                let start = i;
                let mut j = attr_end;
                // Skip whitespace and any chained attributes on the same item.
                loop {
                    while j < n && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j + 1 < n && bytes[j] == b'#' && bytes[j + 1] == b'[' {
                        j = skip_balanced(src, j + 2, b'[', b']');
                    } else {
                        break;
                    }
                }
                // Scan forward to the item's terminating `{ ... }`, `;`, `,`, or enclosing `}`.
                let mut paren = 0usize;
                let mut bracket = 0usize;
                while j < n {
                    if let Some((_, _, end)) = match_raw_string(bytes, j) {
                        j = end;
                        continue;
                    }
                    if bytes[j] == b'"' {
                        j = skip_plain_string(bytes, j);
                        continue;
                    }
                    if bytes[j] == b'\''
                        && let Some(end) = match_char_literal(src, j)
                    {
                        j = end;
                        continue;
                    }
                    match bytes[j] {
                        b'(' => {
                            paren += 1;
                            j += 1;
                        }
                        b')' => {
                            paren = paren.saturating_sub(1);
                            j += 1;
                        }
                        b'[' => {
                            bracket += 1;
                            j += 1;
                        }
                        b']' => {
                            bracket = bracket.saturating_sub(1);
                            j += 1;
                        }
                        b'{' if paren == 0 && bracket == 0 => {
                            j = skip_balanced(src, j + 1, b'{', b'}');
                            break;
                        }
                        b';' | b',' if paren == 0 && bracket == 0 => {
                            j += 1;
                            break;
                        }
                        b'}' if paren == 0 && bracket == 0 => {
                            break;
                        }
                        _ => j += 1,
                    }
                }
                let newlines = src[start..j].bytes().filter(|&b| b == b'\n').count();
                for _ in 0..newlines {
                    out.push('\n');
                }
                i = j;
                continue;
            }
        }
        let ch = src[i..].chars().next().expect("valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn line_of(src: &str, offset: usize) -> usize {
    1 + src[..offset].bytes().filter(|&b| b == b'\n').count()
}

struct StrLit<'a> {
    /// Full raw span start (including `r#"` / `b` / `c` prefix).
    start: usize,
    /// Full raw span end.
    end: usize,
    /// String content with optional trailing `\0` stripped.
    value: &'a str,
}

/// Extract every string literal from comment- and test-stripped Rust source.
fn string_literals(src: &str) -> Vec<StrLit<'_>> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        if let Some((cs, ce, end)) = match_raw_string(bytes, i) {
            let val = src[cs..ce].strip_suffix("\\0").unwrap_or(&src[cs..ce]);
            out.push(StrLit {
                start: i,
                end,
                value: val,
            });
            i = end;
            continue;
        }
        if bytes[i] == b'"' {
            let lit_start = if i > 0
                && (bytes[i - 1] == b'b' || bytes[i - 1] == b'c')
                && (i == 1 || !is_ident_byte(bytes[i - 2]))
            {
                i - 1
            } else {
                i
            };
            let end = skip_plain_string(bytes, i);
            let inner = if end > i + 1 && bytes[end - 1] == b'"' {
                &src[i + 1..end - 1]
            } else {
                &src[i + 1..end]
            };
            let val = inner.strip_suffix("\\0").unwrap_or(inner);
            out.push(StrLit {
                start: lit_start,
                end,
                value: val,
            });
            i = end;
            continue;
        }
        if bytes[i] == b'\''
            && let Some(end) = match_char_literal(src, i)
        {
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

fn switch_suffix(lit: &str) -> Option<&str> {
    let suffix = lit.strip_prefix("VMMATE_")?;
    if suffix.is_empty()
        || !suffix.bytes().all(is_switch_byte)
        || !suffix.bytes().last()?.is_ascii_alphanumeric()
    {
        return None;
    }
    Some(suffix)
}

/// True if `haystack` contains identifier token `needle` (bounded by non-ident chars).
fn has_ident_token(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find(needle) {
        let start = pos + rel;
        let end = start + needle.len();
        let left_ok = start == 0 || !is_ident_byte(hb[start - 1]);
        let right_ok = end == hb.len() || !is_ident_byte(hb[end]);
        if left_ok && right_ok {
            return true;
        }
        pos = start + 1;
    }
    false
}

/// True if `haystack` contains a call to a helper named `env(` (not `.env(` on a Command builder).
fn has_env_helper_call(haystack: &str) -> bool {
    let hb = haystack.as_bytes();
    let mut pos = 0;
    while let Some(rel) = haystack[pos..].find("env(") {
        let start = pos + rel;
        let prev = haystack[..start].trim_end();
        let left_ident = start > 0 && is_ident_byte(hb[start - 1]);
        let is_method = prev.ends_with('.');
        if !left_ident && !is_method {
            return true;
        }
        pos = start + 1;
    }
    false
}

/// True if `before` immediately opens a setter call wrapping the literal.
fn is_setter_before(before: &str) -> bool {
    let t = before.trim_end();
    // Strip optional `w!(` or `&` or `(` around the argument.
    let t = t.trim_end_matches(|c: char| c.is_whitespace() || c == '(' || c == '&');
    let t = t.strip_suffix("w!").unwrap_or(t).trim_end();
    let setters = [
        "set_var",
        "remove_var",
        "env_remove",
        "SetEnvironmentVariableA",
        "SetEnvironmentVariableW",
        "SetEnvironmentVariable",
        ".env",
    ];
    setters.iter().any(|s| t.ends_with(s))
}

/// True if `before` ends with a free `get(` call immediately before the literal (xtajit getter
/// style, e.g. `get("VMMATE_GAMMA")`, not `.get(` on a collection).
fn is_get_call_before(before: &str) -> bool {
    let Some(before_paren) = before
        .trim_end()
        .trim_end_matches('&')
        .trim_end()
        .strip_suffix('(')
    else {
        return false;
    };
    let head = before_paren.trim_end();
    let Some(before_get) = head.strip_suffix("get") else {
        return false;
    };
    let left_ident = before_get
        .as_bytes()
        .last()
        .is_some_and(|&b| is_ident_byte(b));
    let is_method = before_get.trim_end().ends_with('.');
    !left_ident && !is_method
}

/// Find the byte offset right after the previous statement separator (`;`, `{`, or `}`) before
/// `lits[lit_idx]`, skipping over any earlier string literals and ignoring `;` inside `[T; N]`
/// array types or `(...)`.
fn enclosing_stmt_start(src: &str, lits: &[StrLit<'_>], lit_idx: usize) -> usize {
    let bytes = src.as_bytes();
    let mut pos = lits[lit_idx].start;
    let mut prev_lit = lit_idx;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    while pos > 0 {
        while prev_lit > 0 && lits[prev_lit - 1].start >= pos {
            prev_lit -= 1;
        }
        if prev_lit > 0 && pos <= lits[prev_lit - 1].end {
            pos = lits[prev_lit - 1].start;
            prev_lit -= 1;
            continue;
        }
        pos -= 1;
        match bytes[pos] {
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = bracket_depth.saturating_sub(1),
            b')' => paren_depth += 1,
            b'(' => paren_depth = paren_depth.saturating_sub(1),
            b';' if bracket_depth == 0 && paren_depth == 0 => return pos + 1,
            b'{' | b'}' => return pos + 1,
            _ => {}
        }
    }
    0
}

/// True if `lits[lit_idx]` is bound by a `let` / `static` / `const` item of any type (`&str`,
/// `&[u8]`, `&CStr`, arrays/slices, etc.) rather than a comparison or setter.
fn is_binding_context(src: &str, lits: &[StrLit<'_>], lit_idx: usize) -> bool {
    let lit = &lits[lit_idx];
    let stmt_start = enclosing_stmt_start(src, lits, lit_idx);
    let stmt_before = &src[stmt_start..lit.start];
    if is_setter_before(stmt_before) {
        return false;
    }
    // Find the first assignment `=` (not `==`, `!=`, `<=`, `>=`, `=>`) outside string literals.
    let bytes = src.as_bytes();
    let mut i = stmt_start;
    let mut next_lit = lits.partition_point(|l| l.end <= stmt_start);
    let mut eq_pos = None;
    while i < lit.start {
        if next_lit < lit_idx && i >= lits[next_lit].start {
            i = lits[next_lit].end;
            next_lit += 1;
            continue;
        }
        if bytes[i] == b'=' {
            let prev = if i > stmt_start { bytes[i - 1] } else { 0 };
            let next = if i + 1 < lit.start { bytes[i + 1] } else { 0 };
            if !matches!(prev, b'=' | b'!' | b'<' | b'>') && !matches!(next, b'=' | b'>') {
                eq_pos = Some(i);
                break;
            }
        }
        i += 1;
    }
    let Some(eq) = eq_pos else {
        return false;
    };
    let lhs = src[stmt_start..eq].trim();
    let is_binding = (has_ident_token(lhs, "let")
        || has_ident_token(lhs, "static")
        || has_ident_token(lhs, "const"))
        && !has_ident_token(lhs, "if")
        && !has_ident_token(lhs, "while");
    if !is_binding {
        return false;
    }
    // Check that rhs (outside earlier string literals) is a literal/array/slice/tuple binding
    // (only whitespace and `& [ ] ( ) ,`, or a `CStr::from_bytes_*(` wrapper), not an arbitrary
    // call like `map.get("...")` or comparison like `a == "..."`.
    let mut rhs_tokens = String::new();
    let mut j = eq + 1;
    let mut rhs_lit = lits.partition_point(|l| l.end <= j);
    while j < lit.start {
        if rhs_lit < lit_idx && j >= lits[rhs_lit].start {
            j = lits[rhs_lit].end;
            rhs_lit += 1;
            continue;
        }
        let ch = src[j..].chars().next().expect("valid utf-8");
        rhs_tokens.push(ch);
        j += ch.len_utf8();
    }
    let rhs_trimmed = rhs_tokens.trim();
    rhs_trimmed
        .bytes()
        .all(|b| b.is_ascii_whitespace() || matches!(b, b'&' | b'[' | b']' | b'(' | b')' | b','))
        || rhs_trimmed.ends_with("from_bytes_with_nul(")
        || rhs_trimmed.ends_with("from_bytes_until_nul(")
}

/// Reader context for check (a) on registered switches: everything in [`is_reader_context`] plus
/// `get("NAME")` calls (xtajit getter style) and `let`/`static`/`const` bindings of any type.
fn is_registered_reader_context(src: &str, lits: &[StrLit<'_>], lit_idx: usize) -> bool {
    let lit = &lits[lit_idx];
    if is_reader_context(src, lit) {
        return true;
    }
    let lo_bound = lit.start.saturating_sub(320);
    let mut stmt_start = lo_bound;
    for (idx, b) in src[lo_bound..lit.start].bytes().enumerate().rev() {
        if matches!(b, b';' | b'{' | b'}') {
            stmt_start = lo_bound + idx + 1;
            break;
        }
    }
    let before = &src[stmt_start..lit.start];
    if is_setter_before(before) {
        return false;
    }
    is_get_call_before(before) || is_binding_context(src, lits, lit_idx)
}

/// Find every `use ... vmmate_switches ...;` item in comment- and test-stripped Rust source
/// (respecting string and char literals). Any import or rename (`use vmmate_switches as sw;`,
/// `use vmmate_switches::{GAMMA};`, `use vmmate_switches::GAMMA;`, `use vmmate_switches;`, etc.)
/// is returned as `(byte_offset, statement_without_semicolon)`.
fn find_disallowed_uses(stripped: &str) -> Vec<(usize, String)> {
    let bytes = stripped.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        if let Some((_, _, end)) = match_raw_string(bytes, i) {
            i = end;
            continue;
        }
        if bytes[i] == b'"' {
            i = skip_plain_string(bytes, i);
            continue;
        }
        if bytes[i] == b'\''
            && let Some(end) = match_char_literal(stripped, i)
        {
            i = end;
            continue;
        }
        if i + 4 <= n
            && &bytes[i..i + 3] == b"use"
            && bytes[i + 3].is_ascii_whitespace()
            && (i == 0 || !is_ident_byte(bytes[i - 1]))
        {
            let start = i;
            let mut j = i + 4;
            while j < n {
                if let Some((_, _, end)) = match_raw_string(bytes, j) {
                    j = end;
                    continue;
                }
                if bytes[j] == b'"' {
                    j = skip_plain_string(bytes, j);
                    continue;
                }
                if bytes[j] == b'\''
                    && let Some(end) = match_char_literal(stripped, j)
                {
                    j = end;
                    continue;
                }
                if bytes[j] == b';' {
                    let stmt = stripped[start..j].trim();
                    if has_ident_token(stmt, "vmmate_switches") {
                        out.push((start, stmt.to_string()));
                    }
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out
}

/// True if `stmt_before` + `lit` + `stmt_after` matches a switch-reading pattern per D7:
/// `env::var`, `var_os`, `vmmate_brand::var`/`var_os`, `getenv`, `GetEnvironmentVariable`,
/// `env(` helpers, `*switch_on*`, `on_unless_0*`, `on_if_1*`, `allon::on*`, `on_value`,
/// or `const X: &str = "NAME"`.
fn is_reader_context(src: &str, lit: &StrLit<'_>) -> bool {
    // Find enclosing statement boundaries (previous `;` / `{` / `}` within 320 bytes).
    let lo_bound = lit.start.saturating_sub(320);
    let mut stmt_start = lo_bound;
    for (idx, b) in src[lo_bound..lit.start].bytes().enumerate().rev() {
        if matches!(b, b';' | b'{' | b'}') {
            stmt_start = lo_bound + idx + 1;
            break;
        }
    }
    let before = &src[stmt_start..lit.start];

    if is_setter_before(before) {
        return false;
    }

    // Check `const X: &str = "NAME"` (or `&'static str`).
    let bt = before.trim();
    if let Some(rest) = bt.strip_suffix('=') {
        let lhs = rest.trim();
        if has_ident_token(lhs, "const")
            && (lhs.contains("&str") || lhs.contains("&'static str"))
            && !lhs.contains('[')
        {
            return true;
        }
    }

    let hi_bound = (lit.end + 200).min(src.len());
    let mut stmt_end = hi_bound;
    for (idx, b) in src[lit.end..hi_bound].bytes().enumerate() {
        if matches!(b, b';' | b'}') {
            stmt_end = lit.end + idx;
            break;
        }
    }
    let after = &src[lit.end..stmt_end];

    // Patterns directly calling a reader before the literal or on an array containing it.
    let direct_substrings = [
        "env::var",
        "var_os",
        "vmmate_brand::var",
        "getenv",
        "GetEnvironmentVariable",
        "switch_on",
        "on_unless_0",
        "on_if_1",
        "allon::on",
        "on_value",
    ];
    if direct_substrings.iter().any(|p| before.contains(p)) {
        return true;
    }
    if has_env_helper_call(before) {
        return true;
    }

    // Array-of-names reader: `["VMMATE_X", ...].iter().any(|k| env::var(k)...)`
    if before.contains('[')
        && after.contains(']')
        && (direct_substrings.iter().any(|p| after.contains(p)) || has_env_helper_call(after))
    {
        return true;
    }

    false
}

fn should_skip_dir(name: &str) -> bool {
    matches!(name, "tests" | "benches" | "examples" | "target") || name.starts_with("fuzz")
}

fn should_skip_file(name: &str) -> bool {
    name.ends_with("tests.rs") || name.starts_with("tests_") || name == "tests686.rs"
}

struct CrateFile {
    crate_name: String,
    rel_path: String,
    is_build_rs: bool,
    stripped: String,
}

fn walk_rs_files(dir: &Path, root: &Path, crate_name: &str, out: &mut Vec<CrateFile>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if path.is_dir() {
            if should_skip_dir(fname) {
                continue;
            }
            walk_rs_files(&path, root, crate_name, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            if should_skip_file(fname) {
                continue;
            }
            let rel_path = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let is_build_rs = rel_path == format!("crates/{crate_name}/build.rs");
            let raw = fs::read_to_string(&path).expect("read rust source");
            let stripped = drop_test_items(&strip_rust_comments(&raw));
            out.push(CrateFile {
                crate_name: crate_name.to_string(),
                rel_path,
                is_build_rs,
                stripped,
            });
        }
    }
}

fn collect_crate_files(root: &Path) -> Vec<CrateFile> {
    let crates_dir = root.join("crates");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&crates_dir)
        .expect("read crates/")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs {
        let Some(crate_name) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if crate_name == "vmmate-switches" {
            continue;
        }
        walk_rs_files(&dir, root, crate_name, &mut out);
    }
    out
}

fn local_site_suffixes(registered: &BTreeMap<&str, &Switch>) -> BTreeSet<&'static str> {
    let mut covered = BTreeSet::new();
    for &(p, line) in LOCAL_SITES {
        let matched: Vec<&'static str> = string_literals(line)
            .iter()
            .filter_map(|l| {
                let &sw = registered.get(switch_suffix(l.value)?)?;
                (sw.vmmate_name() == l.value).then_some(sw.suffix)
            })
            .collect();
        assert_eq!(
            matched.len(),
            1,
            "LOCAL_SITES ({p:?}, {line:?}) must match one registered switch"
        );
        if p != RT {
            covered.insert(matched[0]);
        }
    }
    covered
}

fn trimmed_line_at(src: &str, offset: usize) -> &str {
    let start = src[..offset].rfind('\n').map_or(0, |i| i + 1);
    let end = src[offset..].find('\n').map_or(src.len(), |i| offset + i);
    src[start..end].trim()
}

fn consume_local_site(
    remaining: &mut BTreeSet<(&'static str, &'static str)>,
    sw: &Switch,
    rel_path: &str,
    src: &str,
    lits: &[StrLit<'_>],
    idx: usize,
) -> bool {
    let lit = &lits[idx];
    if lit.value != sw.vmmate_name() {
        return false;
    }
    if rel_path == RT {
        let stmt = &src[enclosing_stmt_start(src, lits, idx)..lit.start];
        if !is_binding_context(src, lits, idx)
            || !stmt.contains("const D3D_DIGIT_SWITCHES: &[&str] = &[")
        {
            return false;
        }
    }
    let line = trimmed_line_at(src, lit.start);
    let Some(&site) = remaining.iter().find(|&&(p, l)| p == rel_path && l == line) else {
        return false;
    };
    remaining.remove(&site)
}

/// Check (a): no raw literal reads of registered switches outside `vmmate-switches`,
/// and no `use vmmate_switches` imports or renames (`use vmmate_switches as sw;`,
/// `use vmmate_switches::{GAMMA};`, `use vmmate_switches::GAMMA;`, etc.) in non-test code.
#[test]
fn check_a_no_raw_reads_and_qualified_calls_only() {
    let Some(root) = workspace_root() else {
        return;
    };
    let files = collect_crate_files(&root);

    let registered: BTreeMap<&str, &Switch> = ALL.iter().map(|sw| (sw.suffix, *sw)).collect();
    let mut remaining: BTreeSet<(&'static str, &'static str)> = BTreeSet::new();
    for &(p, line) in LOCAL_SITES {
        assert!(
            remaining.insert((p, line)),
            "duplicate LOCAL_SITES ({p:?}, {line:?})"
        );
    }
    let _ = local_site_suffixes(&registered);
    let mut allow_used = vec![false; ALLOW_LITERAL.len()];
    let mut violations = Vec::new();

    for f in &files {
        // 1. Reject any `use vmmate_switches` import or rename.
        for (start, stmt) in find_disallowed_uses(&f.stripped) {
            let ln = line_of(&f.stripped, start);
            violations.push(format!(
                "{}:{}: imports or renames vmmate_switches (`{stmt};`); \
                 fix: remove the `use` and call `vmmate_switches::<IDENT>` fully qualified",
                f.rel_path, ln
            ));
        }

        // 2. Reject raw literal reads (and `get("NAME")` / `let`/`static`/`const` bindings)
        // of any registered switch.
        let lits = string_literals(&f.stripped);
        for (idx, lit) in lits.iter().enumerate() {
            let Some(suf) = switch_suffix(lit.value) else {
                continue;
            };
            let Some(&sw) = registered.get(suf) else {
                continue;
            };
            if !is_registered_reader_context(&f.stripped, &lits, idx) {
                continue;
            }
            if consume_local_site(&mut remaining, sw, &f.rel_path, &f.stripped, &lits, idx) {
                continue;
            }
            if let Some(aidx) = ALLOW_LITERAL
                .iter()
                .position(|&(p, l, _)| p == f.rel_path && l == lit.value)
            {
                allow_used[aidx] = true;
                continue;
            }
            let ln = line_of(&f.stripped, lit.start);
            violations.push(format!(
                "{}:{}: raw read of registered switch {:?}; \
                 fix: use `vmmate_switches::{suf}.on()` / `.value_kill_in(..)` (or add to ALLOW_LITERAL if non-reader)",
                f.rel_path, ln, lit.value
            ));
        }
    }

    for (idx, &(p, l, reason)) in ALLOW_LITERAL.iter().enumerate() {
        if !allow_used[idx] {
            violations.push(format!(
                "crates/vmmate-switches/tests/registry.rs: stale ALLOW_LITERAL ({p:?}, {l:?}, {reason:?}); \
                 fix: remove it from ALLOW_LITERAL"
            ));
        }
    }
    for (p, line) in remaining {
        violations.push(format!(
            "crates/vmmate-switches/tests/registry.rs: stale LOCAL_SITES ({p:?}, {line:?}); \
             fix: update or remove it from LOCAL_SITES"
        ));
    }

    assert!(
        violations.is_empty(),
        "check (a) failed ({} violation(s)):\n  {}",
        violations.len(),
        violations.join("\n  ")
    );
}

/// Check (b): multi-crate ratchet (`KNOWN_SPLIT`).
#[test]
fn check_b_multi_crate_ratchet() {
    let Some(root) = workspace_root() else {
        return;
    };
    let files = collect_crate_files(&root);
    let registered: BTreeSet<&str> = ALL.iter().map(|sw| sw.suffix).collect();

    // suffix -> crate_name -> list of (rel_path:line, is_build_rs)
    let mut by_suffix: BTreeMap<String, BTreeMap<String, Vec<(String, bool)>>> = BTreeMap::new();

    for f in &files {
        for lit in string_literals(&f.stripped) {
            let Some(suf) = switch_suffix(lit.value) else {
                continue;
            };
            if !is_reader_context(&f.stripped, &lit) {
                continue;
            }
            let ln = line_of(&f.stripped, lit.start);
            by_suffix
                .entry(suf.to_string())
                .or_default()
                .entry(f.crate_name.clone())
                .or_default()
                .push((format!("{}:{ln}", f.rel_path), f.is_build_rs));
        }
    }

    let known: BTreeMap<&str, (&str, &str)> = KNOWN_SPLIT
        .iter()
        .map(|&(s, owner, reason)| (s, (owner, reason)))
        .collect();

    let mut violations = Vec::new();

    for (suf, crates) in &by_suffix {
        if crates.len() < 2 || registered.contains(suf.as_str()) {
            continue;
        }
        if !known.contains_key(suf.as_str()) {
            let mut src_sites = Vec::new();
            let mut build_sites = Vec::new();
            for (c, sites) in crates {
                let mut s_list = Vec::new();
                let mut b_list = Vec::new();
                for (loc, is_b) in sites {
                    if *is_b {
                        b_list.push(loc.as_str());
                    } else {
                        s_list.push(loc.as_str());
                    }
                }
                if !s_list.is_empty() {
                    src_sites.push(format!("{c} ({})", s_list.join(", ")));
                }
                if !b_list.is_empty() {
                    build_sites.push(format!("{c} build.rs ({})", b_list.join(", ")));
                }
            }
            let mut all_desc = src_sites;
            all_desc.extend(build_sites);
            violations.push(format!(
                "unregistered multi-crate switch {suf} read in {} crates [{}]; \
                 fix: register `{suf}` in crates/vmmate-switches/src/lib.rs or add to KNOWN_SPLIT",
                crates.len(),
                all_desc.join("; ")
            ));
        }
    }

    for &(suf, owner, reason) in KNOWN_SPLIT {
        if registered.contains(suf) {
            violations.push(format!(
                "crates/vmmate-switches/tests/registry.rs: stale KNOWN_SPLIT entry {suf:?} (owner {owner}, {reason:?}) is now registered in ALL; \
                 fix: remove {suf:?} from KNOWN_SPLIT"
            ));
            continue;
        }
        let crate_count = by_suffix.get(suf).map_or(0, |m| m.len());
        if crate_count < 2 {
            violations.push(format!(
                "crates/vmmate-switches/tests/registry.rs: stale KNOWN_SPLIT entry {suf:?} (owner {owner}, {reason:?}) is only read in {crate_count} crate(s); \
                 fix: remove {suf:?} from KNOWN_SPLIT"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "check (b) multi-crate ratchet failed ({} violation(s)):\n  {}",
        violations.len(),
        violations.join("\n  ")
    );
}

fn split_md_row(line: &str) -> Option<Vec<&str>> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('|')?.strip_suffix('|')?;
    Some(inner.split('|').map(str::trim).collect())
}

fn is_md_separator(cols: &[&str]) -> bool {
    !cols.is_empty()
        && cols.iter().all(|c| {
            let t = c.trim_matches(':').trim();
            !t.is_empty() && t.bytes().all(|b| b == b'-')
        })
}

fn first_ascii_word_lower(cell: &str) -> String {
    let start = cell
        .find(|c: char| c.is_ascii_alphanumeric())
        .unwrap_or(cell.len());
    cell[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Check (c): `docs/release/all-on-switches.md` parity for registered `On`/`Off` switches.
#[test]
fn check_c_all_on_switches_doc_parity() {
    let Some(root) = workspace_root() else {
        return;
    };
    let doc_path = root.join("docs/release/all-on-switches.md");
    let doc = fs::read_to_string(&doc_path).expect("read docs/release/all-on-switches.md");
    let lines: Vec<&str> = doc.lines().collect();

    let registered: BTreeMap<&str, &Switch> = ALL.iter().map(|sw| (sw.suffix, *sw)).collect();
    let local_suffixes = local_site_suffixes(&registered);
    let value_doc: BTreeMap<&str, &str> = DIRECT_VALUE_DOC.iter().copied().collect();
    assert_eq!(
        value_doc.len(),
        DIRECT_VALUE_DOC.len(),
        "duplicate DIRECT_VALUE_DOC"
    );
    let direct_values: BTreeSet<&str> = ALL
        .iter()
        .filter(|sw| local_suffixes.contains(sw.suffix) && sw.default == SwitchDefault::Value)
        .map(|sw| sw.suffix)
        .collect();
    assert_eq!(
        value_doc.keys().copied().collect::<BTreeSet<_>>(),
        direct_values,
        "DIRECT_VALUE_DOC must match local-reader Default::Value switches in ALL"
    );
    let mut direct_hits: BTreeMap<&str, Vec<usize>> = local_suffixes
        .iter()
        .map(|&suf| (suf, Vec::new()))
        .collect();

    let mut violations = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(header) = split_md_row(lines[i]) else {
            i += 1;
            continue;
        };
        let Some(sep) = lines.get(i + 1).and_then(|l| split_md_row(l)) else {
            i += 1;
            continue;
        };
        if !is_md_separator(&sep) {
            i += 1;
            continue;
        }
        // Only inspect tables whose header has an `after`, `now`, or `default` column.
        let default_col = header.iter().position(|h| {
            let hl = h.to_ascii_lowercase();
            hl == "after" || hl == "now" || hl == "default"
        });
        i += 2;
        while i < lines.len() {
            let Some(cols) = split_md_row(lines[i]) else {
                break;
            };
            if let Some(dcol) = default_col
                && cols.len() > dcol
                && let Some(first_token) = cols[0].split_whitespace().next()
                && let Some(suf) = switch_suffix(first_token.trim_matches('`'))
                && let Some(&sw) = registered.get(suf)
            {
                let ln = i + 1;
                let name = first_token.trim_matches('`');
                if local_suffixes.contains(sw.suffix) {
                    let expected = sw.vmmate_name();
                    if name != expected {
                        violations.push(format!(
                            "docs/release/all-on-switches.md:{ln}: {first_token} uses wrong prefix \
                             for switch vmmate_switches::{suf} (expected {expected})"
                        ));
                        i += 1;
                        continue;
                    }
                    direct_hits.get_mut(sw.suffix).unwrap().push(ln);
                }
                let want = match sw.default {
                    SwitchDefault::On => "on",
                    SwitchDefault::Off => "off",
                    SwitchDefault::Value => {
                        let Some(&w) = value_doc.get(sw.suffix) else {
                            i += 1;
                            continue;
                        };
                        w
                    }
                };
                let got = first_ascii_word_lower(cols[dcol]);
                if got != want {
                    violations.push(format!(
                        "docs/release/all-on-switches.md:{ln}: {first_token} column `{}` says {:?} (first word {:?}) \
                         but vmmate_switches::{suf} expects {:?} (Default::{:?}); \
                         fix: align the doc row with crates/vmmate-switches/src/lib.rs",
                        header[dcol], cols[dcol], got, want, sw.default
                    ));
                }
            }
            i += 1;
        }
    }

    for (suf, hit_lines) in direct_hits {
        if hit_lines.len() != 1 {
            violations.push(format!(
                "docs/release/all-on-switches.md: direct-spelling switch vmmate_switches::{suf} \
                 must appear once in a switch table (found {} at lines {hit_lines:?})",
                hit_lines.len()
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "check (c) all-on-switches.md parity failed ({} violation(s)):\n  {}",
        violations.len(),
        violations.join("\n  ")
    );
}

fn strip_c_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < n && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }
        if bytes[i] == b'"' {
            let end = skip_plain_string(bytes, i);
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        let ch = src[i..].chars().next().expect("valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_c_env_reads(code: &str) -> Vec<String> {
    let bytes = code.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        if bytes[i] == b'"' {
            let end = skip_plain_string(bytes, i);
            let inner = if end > i + 1 && bytes[end - 1] == b'"' {
                &code[i + 1..end - 1]
            } else {
                &code[i + 1..end]
            };
            if switch_suffix(inner).is_some() {
                let mut p = i;
                // Skip optional `L` wide-string prefix.
                if p > 0 && bytes[p - 1] == b'L' && (p == 1 || !is_ident_byte(bytes[p - 2])) {
                    p -= 1;
                }
                let before = code[..p].trim_end();
                if let Some(before_paren) = before.strip_suffix('(') {
                    let fn_name = before_paren
                        .trim_end()
                        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .next()
                        .unwrap_or("");
                    let is_c_reader = fn_name.ends_with("getenv")
                        || matches!(
                            fn_name,
                            "GetEnvironmentVariable"
                                | "GetEnvironmentVariableA"
                                | "GetEnvironmentVariableW"
                        );
                    if is_c_reader {
                        out.push(inner.to_string());
                    }
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }
    out
}

fn walk_engine_c_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            walk_engine_c_files(&path, out);
        } else if let Some(ext) = path.extension().and_then(|s| s.to_str())
            && matches!(ext, "patch" | "c" | "h" | "m")
        {
            out.push(path);
        }
    }
}

/// Check (d): Wine C reader declaration and controller export check.
#[test]
fn check_d_wine_c_readers() {
    let Some(root) = workspace_root() else {
        return;
    };
    let engine_dir = root.join("engine");
    let mut engine_files = Vec::new();
    walk_engine_c_files(&engine_dir, &mut engine_files);

    // suffix -> list of "rel_path:line"
    let mut c_hits: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for path in engine_files {
        let rel = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let raw = fs::read_to_string(&path).expect("read engine file");
        let is_patch = path.extension().and_then(|s| s.to_str()) == Some("patch");
        if is_patch {
            for (idx, line) in raw.lines().enumerate() {
                if !line.starts_with('+') || line.starts_with("+++") {
                    continue;
                }
                let cleaned = strip_c_comments(&line[1..]);
                for name in extract_c_env_reads(&cleaned) {
                    if let Some(suf) = switch_suffix(&name) {
                        c_hits
                            .entry(suf.to_string())
                            .or_default()
                            .push(format!("{rel}:{}", idx + 1));
                    }
                }
            }
        } else {
            let cleaned = strip_c_comments(&raw);
            for (idx, line) in cleaned.lines().enumerate() {
                for name in extract_c_env_reads(line) {
                    if let Some(suf) = switch_suffix(&name) {
                        c_hits
                            .entry(suf.to_string())
                            .or_default()
                            .push(format!("{rel}:{}", idx + 1));
                    }
                }
            }
        }
    }

    let policy_raw = fs::read_to_string(root.join("crates/vmmate/src/policy.rs"))
        .expect("read crates/vmmate/src/policy.rs");
    let policy = drop_test_items(&strip_rust_comments(&policy_raw));

    let mut violations = Vec::new();
    for sw in ALL {
        let hits = c_hits.get(sw.suffix);
        if let Some(locs) = hits {
            if !sw.c_reader {
                violations.push(format!(
                    "{}: Wine C reads registered switch {} but `c_reader` is false; \
                     fix: set `c_reader: true` on `vmmate_switches::{}` and export it explicitly in crates/vmmate/src/policy.rs",
                    locs.join(", "),
                    sw.suffix,
                    sw.suffix
                ));
            }
        } else if sw.c_reader {
            violations.push(format!(
                "crates/vmmate-switches/src/lib.rs: {} has `c_reader: true` but no Wine C reader was found in engine/**; \
                 fix: set `c_reader: false`",
                sw.suffix
            ));
        }

        if sw.c_reader {
            let export_pat = format!("vmmate_switches::{}.export_bool()", sw.suffix);
            if !policy.contains(&export_pat) {
                violations.push(format!(
                    "crates/vmmate/src/policy.rs: `c_reader` switch {} is missing explicit export `{export_pat}`; \
                     fix: export it in ConfinedSpawner::child_env",
                    sw.suffix
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "check (d) Wine C reader check failed ({} violation(s)):\n  {}",
        violations.len(),
        violations.join("\n  ")
    );
}

#[test]
fn lexer_strips_nested_comments_raw_strings_and_cfg_test() {
    let sample = r###"
// std::env::var("VMMATE_IN_LINE_COMMENT")
/* outer /* inner "VMMATE_IN_NESTED_COMMENT" */ still comment */
pub fn prod() {
    let _ = std::env::var("VMMATE_REAL_READ");
    let _ = c"VMMATE_CSTR";
    let _ = b"VMMATE_BSTR";
    let _ = cr#"VMMATE_CRSTR"#;
    let _ = r#"not a // comment /* or */ }"#;
}
#[cfg(test)]
mod tests {
    fn t() {
        let s = r#"} still inside raw string }"#;
        let _ = std::env::var("VMMATE_IN_CFG_TEST");
        let _ = s;
    }
}
#[cfg(all(test, target_os = "macos"))]
fn mac_only_test() {
    let _ = std::env::var("VMMATE_IN_CFG_ALL_TEST");
}
pub fn after_tests() {
    let _ = std::env::var("VMMATE_AFTER_TESTS");
}
"###;
    let stripped = drop_test_items(&strip_rust_comments(sample));
    assert_eq!(stripped.lines().count(), sample.lines().count());
    let lits: Vec<&str> = string_literals(&stripped)
        .into_iter()
        .map(|l| l.value)
        .collect();
    assert!(lits.contains(&"VMMATE_REAL_READ"));
    assert!(lits.contains(&"VMMATE_CSTR"));
    assert!(lits.contains(&"VMMATE_BSTR"));
    assert!(lits.contains(&"VMMATE_CRSTR"));
    assert!(lits.contains(&"VMMATE_AFTER_TESTS"));
    assert!(!lits.contains(&"VMMATE_IN_LINE_COMMENT"));
    assert!(!lits.contains(&"VMMATE_IN_NESTED_COMMENT"));
    assert!(!lits.contains(&"VMMATE_IN_CFG_TEST"));
    assert!(!lits.contains(&"VMMATE_IN_CFG_ALL_TEST"));
}

#[test]
fn c_reader_parser_handles_comments_wide_strings_and_unclosed_quotes() {
    let sample = r#"
        /* getenv("VMMATE_IN_COMMENT") */
        const char *a = getenv("VMMATE_FOO");
        GetEnvironmentVariableW(L"VMMATE_BAR", buf, 16);
        const char *unclosed = "
    "#;
    let cleaned = strip_c_comments(sample);
    let hits = extract_c_env_reads(&cleaned);
    assert_eq!(hits, vec!["VMMATE_FOO", "VMMATE_BAR"]);
}

#[test]
fn check_a_catches_use_renames_imports_get_and_bindings() {
    let uses_src = r#"
// use vmmate_switches as commented_out;
use vmmate_switches as sw;
use vmmate_switches::{GAMMA};
use vmmate_switches::GAMMA;
use vmmate_switches::*;
use vmmate_switches_helper::ok;
pub fn f() {
    let _ = "use vmmate_switches as in_string;";
    let _ = vmmate_switches::GAMMA.on();
}
"#;
    let stripped_uses = drop_test_items(&strip_rust_comments(uses_src));
    let bad_uses: Vec<String> = find_disallowed_uses(&stripped_uses)
        .into_iter()
        .map(|(_, s)| s)
        .collect();
    assert_eq!(
        bad_uses,
        vec![
            "use vmmate_switches as sw",
            "use vmmate_switches::{GAMMA}",
            "use vmmate_switches::GAMMA",
            "use vmmate_switches::*",
        ]
    );

    let reads_src = r#"
const S_STR: &str = "VMMATE_GAMMA";
const S_BYTES: &[u8] = b"VMMATE_GAMMA\0";
static S_CSTR: &std::ffi::CStr = c"VMMATE_GAMMA";
const S_ARR: [&str; 2] = ["VMMATE_GAMMA", "VMMATE_D3D_DIAG"];
fn f(get: impl Fn(&str) -> Option<String>, map: &std::collections::HashMap<&str, &str>) {
    if get("VMMATE_GAMMA").is_some() {}
    let a = "VMMATE_GAMMA";
    let _ = a;
    let _ = map.get("VMMATE_GAMMA");
    let eq = a == "VMMATE_GAMMA";
    let _ = eq;
    cmd.env("VMMATE_GAMMA", "1");
}
"#;
    let stripped_reads = drop_test_items(&strip_rust_comments(reads_src));
    let lits = string_literals(&stripped_reads);
    let check_a_hits: Vec<(&str, usize)> = lits
        .iter()
        .enumerate()
        .filter(|&(i, _)| is_registered_reader_context(&stripped_reads, &lits, i))
        .map(|(_, l)| (l.value, line_of(&stripped_reads, l.start)))
        .collect();
    // Lines 2..8: const &str, const &[u8], static &CStr, both array entries, get(...), let a = ...
    // Lines 10..13: map.get(...), a == "...", cmd.env(...) are NOT caught.
    assert_eq!(
        check_a_hits,
        vec![
            ("VMMATE_GAMMA", 2),
            ("VMMATE_GAMMA", 3),
            ("VMMATE_GAMMA", 4),
            ("VMMATE_GAMMA", 5),
            ("VMMATE_D3D_DIAG", 5),
            ("VMMATE_GAMMA", 7),
            ("VMMATE_GAMMA", 8),
        ]
    );
    // Check (b) keeps its original reader set (only `const X: &str = ...`, not `get(` or `let`).
    let check_b_hits: Vec<(&str, usize)> = lits
        .iter()
        .filter(|l| is_reader_context(&stripped_reads, l))
        .map(|l| (l.value, line_of(&stripped_reads, l.start)))
        .collect();
    assert_eq!(check_b_hits, vec![("VMMATE_GAMMA", 2)]);

    // Check (c) strips backticks from the switch name cell.
    assert_eq!(
        switch_suffix("`VMMATE_GAMMA`".trim_matches('`')),
        Some("GAMMA")
    );
}

#[test]
fn local_site_ratchet_rejects_mutations() {
    let probe =
        |rem: &mut BTreeSet<(&'static str, &'static str)>, sw: &Switch, path: &str, src: &str| {
            let stripped = drop_test_items(&strip_rust_comments(src));
            let lits = string_literals(&stripped);
            lits.iter()
                .enumerate()
                .filter(|&(i, _)| is_registered_reader_context(&stripped, &lits, i))
                .map(|(i, _)| consume_local_site(rem, sw, path, &stripped, &lits, i))
                .collect::<Vec<_>>()
        };

    let vra = &vmmate_switches::X86_VRA;
    let wake1 = &vmmate_switches::D3D_CS_WAKE1;
    let vra_site = (XT, r#"vra: on_unless_0("VMMATE_X86_VRA"),"#);
    let rt_site = (RT, r#""VMMATE_D3D_CS_WAKE1","#);

    let mut rem = BTreeSet::from([vra_site]);
    let dup = "fn f() { let _ = S {\n    vra: on_unless_0(\"VMMATE_X86_VRA\"),\n    vra: on_unless_0(\"VMMATE_X86_VRA\"),\n}; }";
    assert_eq!(probe(&mut rem, vra, XT, dup), vec![true, false]);
    assert!(rem.is_empty());

    let mut rem = BTreeSet::from([vra_site]);
    for (path, src) in [
        (
            XT,
            "fn f() { let _ = S {\n    vra: std::env::var(\"VMMATE_X86_VRA\").is_ok(),\n}; }",
        ),
        (
            WOW,
            "fn f() { let _ = S {\n    vra: on_unless_0(\"VMMATE_X86_VRA\"),\n}; }",
        ),
    ] {
        assert_eq!(probe(&mut rem, vra, path, src), vec![false]);
    }
    assert_eq!(rem.len(), 1);

    let mut rem = BTreeSet::from([rt_site]);
    for src in [
        "fn f() { let _ = get(\n    \"VMMATE_D3D_CS_WAKE1\",\n); }",
        "const OTHER: &[&str] = &[\n    \"VMMATE_D3D_CS_WAKE1\",\n];",
    ] {
        assert_eq!(probe(&mut rem, wake1, RT, src), vec![false]);
    }
    let ok_rt = "const D3D_DIGIT_SWITCHES: &[&str] = &[\n    \"VMMATE_D3D_CS_WAKE1\",\n    \"VMMATE_D3D_CS_WAKE1\",\n];";
    assert_eq!(probe(&mut rem, wake1, RT, ok_rt), vec![true, false]);
    assert!(rem.is_empty());
}
