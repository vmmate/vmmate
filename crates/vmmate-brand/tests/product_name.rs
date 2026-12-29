//! Guard test: the user-facing product name is `VMMate`, never lowercase `vmmate`.
//!
//! Technical identifiers stay lowercase: CLI commands/subcommands, stderr program prefixes,
//! enum/switch values, paths, file names, URLs, env vars, bundle IDs, and protocol/log markers.
//!
//! Std-only (no third-party crates). Every entry in [`EXCEPTIONS`] must match at least once;
//! stale entries fail the test so the table never rots.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Crates whose `src/**` (excluding test files and `#[cfg(test)] mod ... { ... }`) are scanned.
const GUARDED_CRATES: &[&str] = &[
    "vmmate-statusbar",
    "vmmate",
    "vmmate-brand",
    "vmmate-update",
    "vmmate-store",
    "vmmate-storeguard",
    "vmmate-macsteam",
    "vmmate-compatdb",
    "vmmate-mcplaunch",
    "vmmate-xvol",
    "vmmate-urlbroker",
];

/// Hand-written and generated user-facing docs checked outside inline code spans and code fences.
/// `docs/agents/*.md` are added dynamically from disk.
#[rustfmt::skip] // one path per line, also where a line is left out
const USER_DOCS: &[&str] = &[
    "README.md",
    "docs/release/uninstall.md",
];

/// CLI subcommands recognised inline (`vmmate <subcmd>`) outside `vmmate-statusbar`.
/// Deliberately omits English nouns (`home`, `apps`, `store`, `tools`, `profile`, `controller`,
/// `update`) so prose like "vmmate home folder" or "vmmate apps" is never exempted inline; those
/// subcommands are recognised only in `USAGE:` blocks or as leading stderr prefixes.
const INLINE_SUBCOMMANDS: &[&str] = &[
    "mcp",
    "selftest",
    "call",
    "recipe",
    "share",
    "setup",
    "base-identity",
    "base-move",
    "nocrash",
    "diagnostics",
    "macsteam",
    "steam-designate",
    "--version",
    "{ver}",
    "{BROKER_ARG}",
    "{PROXY_ARG}",
    "__egress-proxy",
    "__file-dialogs",
    "__url-broker",
    "__sandbox-probe",
];

/// Full set of real CLI subcommands recognised inside `USAGE:` blocks (`vmmate <subcmd>`).
const USAGE_SUBCOMMANDS: &[&str] = &[
    "mcp",
    "agents",
    "selftest",
    "tools",
    "profile",
    "call",
    "controller",
    "recipe",
    "share",
    "apps",
    "setup",
    "base-identity",
    "base-move",
    "nocrash",
    "diagnostics",
    "home",
    "macsteam",
    "store",
    "steam-designate",
    "update",
    "--version",
    "{BROKER_ARG}",
    "{PROXY_ARG}",
];

/// Leading stderr/log program prefixes (`vmmate <subprefix>`) recognised by position at line start
/// outside `vmmate-statusbar`.
const STDERR_SUBPREFIXES: &[&str] = &[
    "agents:",
    "apps import:",
    "apps open:",
    "apps:",
    "controller:",
    "diagnostics preview:",
    "diagnostics save:",
    "diagnostics:",
    "egress proxy:",
    "nocrash:",
    "recipe:",
    "setup bases:",
    "setup:",
    "share:",
    "store guard:",
    "store:",
    "update:",
    "URL broker:",
    "{BROKER_ARG}:",
];

/// Explicit exception table: `(repo_relative_path, exact_snippet, reason)`.
///
/// An entry exempts a `vmmate` occurrence only when `exact_snippet` appears in the checked text
/// and its byte range encloses that occurrence, so a new lowercase `vmmate` added elsewhere in
/// the same string literal is still caught. Every entry must match at least once.
///
/// `crates/vmmate/src/baserefresh.rs` is scanned too. It has only `vmmate:` stderr prefixes and
/// a `vmmate setup bases` command, so it needs no entry.
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    (
        "crates/vmmate/src/agents.rs",
        "`vmmate agents`",
        "the `vmmate agents` CLI subcommand",
    ),
    (
        "crates/vmmate/src/agents.rs",
        "vmmate agents show",
        "the `vmmate agents` CLI subcommand",
    ),
    (
        "crates/vmmate/src/agents.rs",
        "vmmate agents add",
        "the `vmmate agents` CLI subcommand",
    ),
    (
        "crates/vmmate/src/agents.rs",
        "claude mcp get vmmate",
        "the MCP entry's key in an agent's config",
    ),
    (
        "crates/vmmate/src/agents.rs",
        "codex mcp get vmmate",
        "the MCP entry's key in an agent's config",
    ),
    (
        "crates/vmmate/src/agents.rs",
        "remove \"vmmate\".",
        "the MCP entry's key in an agent's config",
    ),
    (
        "crates/vmmate/src/agents.rs",
        "the \"vmmate\" entry",
        "the MCP entry's key in an agent's config",
    ),
    (
        "crates/vmmate/src/agents.rs",
        "old \"vmmate\" entry",
        "the MCP entry's key in an agent's config",
    ),
    // crates/vmmate-statusbar (no automatic command exemption applies in this crate)
    (
        "crates/vmmate-statusbar/src/apps.rs",
        "# added by vmmate",
        "shell profile marker comment matched when removing/updating ~/.zprofile",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate diagnostics preview: no listing",
        "names the vmmate diagnostics preview CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate diagnostics save: no zip",
        "names the vmmate diagnostics save CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate diagnostics save: unexpected path {}",
        "names the vmmate diagnostics save CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate diagnostics {what} gave no answer",
        "names the vmmate diagnostics CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate diagnostics {what} failed",
        "names the vmmate diagnostics CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate macsteam gave no answer",
        "names the vmmate macsteam CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate macsteam failed",
        "names the vmmate macsteam CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/cli.rs",
        "vmmate setup windows ended without a result",
        "names the vmmate setup windows CLI subcommand",
    ),
    (
        "crates/vmmate-statusbar/src/copy.rs",
        "its vmmate command link",
        "names the lowercase vmmate CLI command symlink",
    ),
    (
        "crates/vmmate-statusbar/src/copy.rs",
        "use the vmmate command.",
        "names the lowercase vmmate CLI command",
    ),
    (
        "crates/vmmate-statusbar/src/model.rs",
        "claude mcp add --scope user vmmate -- {quoted} mcp",
        "shell command registering the MCP server under the lowercase vmmate server key",
    ),
    // crates/vmmate
    (
        "crates/vmmate/src/egress/mod.rs",
        "needs the vmmate binary",
        "names the lowercase vmmate CLI executable",
    ),
    (
        "crates/vmmate/src/engine/openwine.rs",
        "vmmate .NET runtime",
        "legacy engine window-title prefix matched alongside VMMate until engine updates",
    ),
    (
        "crates/vmmate/src/engine/openwine.rs",
        "vmmate HTML engine",
        "legacy engine window-title prefix matched alongside VMMate until engine updates",
    ),
    (
        "crates/vmmate/src/filedialogs/mod.rs",
        "need the vmmate binary",
        "names the lowercase vmmate CLI executable",
    ),
    (
        "crates/vmmate/src/hivesnap.rs",
        "vmmate hive key v1\0",
        "key-derivation domain separator",
    ),
    (
        "crates/vmmate/src/hostcrash.rs",
        "vmmate host crash report",
        "host crash report header marker parsed by tools and tests",
    ),
    (
        "crates/vmmate/src/hostid.rs",
        "vmmate base identity\0{seed}",
        "deterministic base-identity hash domain separator",
    ),
    (
        "crates/vmmate/src/mapped.rs",
        "0081;{:08x};vmmate;",
        "macOS com.apple.quarantine xattr agent-name field",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "Direct3D 11 implementation: vmmate (",
        "enum value \"vmmate\" in MCP tool schema description",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "Direct3D 9 implementation: vmmate (",
        "enum value \"vmmate\" in MCP tool schema description",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "Direct3D 8 implementation: vmmate (",
        "enum value \"vmmate\" in MCP tool schema description",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "DirectDraw 7 / Direct3D 7 implementation: vmmate (",
        "enum value \"vmmate\" in MCP tool schema description",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "Direct3D 12 next to d3d11 vmmate: vmmate (the default with d3d11 vmmate:",
        "enum value \"vmmate\" for d3d11/d3d12 in MCP tool schema description",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "d3d11/d3d9/d3d8/ddraw (vmmate|wine), d3d12 (vmmate|wine|none)",
        "enum values in profile_set MCP tool description",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "d3d11/d3d9 \"vmmate\"",
        "enum value \"vmmate\" in frame_stats MCP tool description",
    ),
    (
        "crates/vmmate/src/mcp.rs",
        "d3d12 \"vmmate\" needs d3d11 \"vmmate\"",
        "enum values in d3d12 validation error",
    ),
    (
        "crates/vmmate/src/media.rs",
        "vmmate AV1 Video Decoder MFT",
        "registry value name paired with the engine",
    ),
    (
        "crates/vmmate/src/media.rs",
        "vmmate Vorbis Audio Decoder MFT",
        "registry value name paired with the engine",
    ),
    (
        "crates/vmmate/src/policy.rs",
        "create a file in the vmmate home outside the environment",
        "policy.rs sandbox probe name",
    ),
    (
        "crates/vmmate/src/policy.rs",
        "grant: a grant holding a vmmate home does not open it (another environment)",
        "policy.rs sandbox probe name",
    ),
    (
        "crates/vmmate/src/policy.rs",
        "control: POSIX shm under vmmate's own prefix",
        "policy.rs sandbox probe name",
    ),
    (
        "crates/vmmate/src/policy.rs",
        "vmmate home file absent",
        "policy.rs sandbox probe name",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "d3d12 vmmate: this environment's d3d12.dll is not a VMMate forwarder",
        "d3d12 switch value \"vmmate\"",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "d3d12 vmmate: this environment's d3d12.dll is an older VMMate forwarder, but",
        "d3d12 switch value \"vmmate\"",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "d3d12 vmmate: this environment's d3d12.dll is an older VMMate forwarder and",
        "d3d12 switch value \"vmmate\"",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "d3d12 vmmate is not available in this environment (it needs d3d11 vmmate",
        "d3d12 and d3d11 switch values \"vmmate\"",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "d3d11/d3d9 \"vmmate\"",
        "enum value \"vmmate\" in frame_stats note",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "{name} {o:?}: use \"wine\" or \"vmmate\"",
        "enum value \"vmmate\" in d3d option validation error",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "is not \"wine\" or \"vmmate\"; d3d8/ddraw stay VMMate's",
        "enum value \"vmmate\" in VMMATE_D3D8_DDRAW_DEFAULT warning",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "{} vmmate: this environment's Direct3D is not this controller's",
        "d3d switch value \"vmmate\"",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "use \"none\" (default), \"wine\" or \"vmmate\"",
        "enum value \"vmmate\" in d3d12 validation error",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "VMMATE_D3D_DEFAULT={t:?} unknown (wine|vmmate)",
        "enum value \"vmmate\" in VMMATE_D3D_DEFAULT warning",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "VMMATE_D3D={t:?} unknown (wine|vmmate)",
        "enum value \"vmmate\" in VMMATE_D3D warning",
    ),
    (
        "crates/vmmate/src/runtime.rs",
        "d3d11 {o:?}: use \"wine\" or \"vmmate\"",
        "enum value \"vmmate\" in d3d11 validation error",
    ),
    (
        "crates/vmmate/src/urlbroker.rs",
        "needs the vmmate binary",
        "names the lowercase vmmate CLI executable",
    ),
    // crates/vmmate-update
    (
        "crates/vmmate-update/src/install.rs",
        "vmmate ",
        "stdout prefix matched against `vmmate --version`",
    ),
    // docs/agents/mcp-tools.md (generated directly from crates/vmmate/src/mcp.rs)
    (
        "docs/agents/mcp-tools.md",
        "cargo test -p vmmate mcp_tools_doc_is_current",
        "the command that regenerates the file names the crate",
    ),
    (
        "docs/agents/mcp-tools.md",
        "Direct3D 11 implementation: vmmate (",
        "generated enum value \"vmmate\" for d3d11",
    ),
    (
        "docs/agents/mcp-tools.md",
        "Direct3D 9 implementation: vmmate (",
        "generated enum value \"vmmate\" for d3d9",
    ),
    (
        "docs/agents/mcp-tools.md",
        "Direct3D 8 implementation: vmmate (",
        "generated enum value \"vmmate\" for d3d8",
    ),
    (
        "docs/agents/mcp-tools.md",
        "DirectDraw 7 / Direct3D 7 implementation: vmmate (",
        "generated enum value \"vmmate\" for ddraw",
    ),
    (
        "docs/agents/mcp-tools.md",
        "Direct3D 12 next to d3d11 vmmate: vmmate (the default with d3d11 vmmate:",
        "generated enum value \"vmmate\" for d3d11/d3d12",
    ),
    (
        "docs/agents/mcp-tools.md",
        "d3d11/d3d9/d3d8/ddraw (vmmate|wine), d3d12 (vmmate|wine|none)",
        "generated enum values for profile_set",
    ),
    (
        "docs/agents/mcp-tools.md",
        "d3d11/d3d9 \"vmmate\"",
        "generated enum value \"vmmate\" for frame_stats",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    file: String,
    line: usize,
    snippet: String,
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("vmmate-brand lives at crates/vmmate-brand")
        .to_path_buf()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Collect string literals `(1-based start line, decoded content)` from Rust source, skipping
/// line and nested block comments, char/byte-char literals, lifetimes, and `#[cfg(test)] mod`
/// inline modules.
fn lex_rust_literals(src: &str) -> Vec<(usize, String)> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut out = Vec::new();

    while i < n {
        // Line comment.
        if bytes[i..].starts_with(b"//") {
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment.
        if bytes[i..].starts_with(b"/*") {
            let (next_i, added_lines) = skip_block_comment(bytes, i);
            i = next_i;
            line += added_lines;
            continue;
        }
        // Inline `#[cfg(test)] mod <ident> { ... }` module.
        if bytes[i..].starts_with(b"#[cfg(test)]")
            && let Some((next_i, added_lines)) = try_skip_cfg_test_mod(bytes, i)
        {
            i = next_i;
            line += added_lines;
            continue;
        }
        // Raw string / raw byte string / raw C string: `r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`.
        let prev_is_ident = i > 0 && is_ident_byte(bytes[i - 1]);
        if !prev_is_ident && let Some((next_i, added_lines, content)) = try_lex_raw_string(src, i) {
            out.push((line, content));
            i = next_i;
            line += added_lines;
            continue;
        }
        // Normal / byte / C string: `"..."`, `b"..."`, `c"..."`.
        let normal_str_start = if bytes[i] == b'"' {
            Some(i + 1)
        } else if !prev_is_ident
            && matches!(bytes[i], b'b' | b'c')
            && i + 1 < n
            && bytes[i + 1] == b'"'
        {
            Some(i + 2)
        } else {
            None
        };
        if let Some(body_start) = normal_str_start {
            let start_line = line;
            let (next_i, added_lines, content) = lex_quoted_string(src, body_start);
            out.push((start_line, content));
            i = next_i;
            line += added_lines;
            continue;
        }
        // Char literal `'x'`, `'\''`, `'\u{...}'`, or byte char literal `b'x'`, vs lifetime `'a`.
        if bytes[i] == b'\'' {
            if let Some(next_i) = try_skip_char_literal(src, i + 1) {
                i = next_i;
                continue;
            }
        } else if !prev_is_ident
            && bytes[i] == b'b'
            && i + 1 < n
            && bytes[i + 1] == b'\''
            && let Some(next_i) = try_skip_char_literal(src, i + 2)
        {
            i = next_i;
            continue;
        }

        if bytes[i] == b'\n' {
            line += 1;
        }
        i += 1;
    }

    out
}

fn skip_block_comment(bytes: &[u8], start: usize) -> (usize, usize) {
    let n = bytes.len();
    let mut i = start + 2;
    let mut depth = 1usize;
    let mut lines = 0usize;
    while i < n && depth > 0 {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
        } else {
            if bytes[i] == b'\n' {
                lines += 1;
            }
            i += 1;
        }
    }
    (i, lines)
}

fn try_skip_cfg_test_mod(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let n = bytes.len();
    let mut j = start + b"#[cfg(test)]".len();
    let mut lines = 0usize;
    // Skip whitespace, comments, and additional attributes (e.g. `#[allow(...)]`) before `mod`.
    loop {
        while j < n && bytes[j].is_ascii_whitespace() {
            if bytes[j] == b'\n' {
                lines += 1;
            }
            j += 1;
        }
        if j < n && bytes[j..].starts_with(b"//") {
            while j < n && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if j < n && bytes[j..].starts_with(b"/*") {
            let (next_j, added) = skip_block_comment(bytes, j);
            j = next_j;
            lines += added;
            continue;
        }
        if j < n && bytes[j..].starts_with(b"#[") {
            let mut bracket = 0usize;
            while j < n {
                if bytes[j] == b'[' {
                    bracket += 1;
                } else if bytes[j] == b']' {
                    bracket = bracket.saturating_sub(1);
                    if bracket == 0 {
                        j += 1;
                        break;
                    }
                } else if bytes[j] == b'\n' {
                    lines += 1;
                }
                j += 1;
            }
            continue;
        }
        break;
    }

    if bytes[j..].starts_with(b"pub") && j + 3 < n && bytes[j + 3].is_ascii_whitespace() {
        j += 3;
        while j < n && bytes[j].is_ascii_whitespace() {
            if bytes[j] == b'\n' {
                lines += 1;
            }
            j += 1;
        }
    }
    if !bytes[j..].starts_with(b"mod") || j + 3 >= n || !bytes[j + 3].is_ascii_whitespace() {
        return None;
    }
    j += 3;
    while j < n && bytes[j].is_ascii_whitespace() {
        if bytes[j] == b'\n' {
            lines += 1;
        }
        j += 1;
    }
    // Skip module identifier.
    let ident_start = j;
    while j < n && is_ident_byte(bytes[j]) {
        j += 1;
    }
    if j == ident_start {
        return None;
    }
    while j < n && bytes[j].is_ascii_whitespace() {
        if bytes[j] == b'\n' {
            lines += 1;
        }
        j += 1;
    }
    // External `mod tests;` has `;`, not `{`: nothing to skip in this file.
    if j >= n || bytes[j] != b'{' {
        return None;
    }
    // Skip balanced `{ ... }`, respecting comments and string literals inside the test module.
    j += 1;
    let mut depth = 1usize;
    let src_str = std::str::from_utf8(bytes).ok()?;
    while j < n && depth > 0 {
        if bytes[j..].starts_with(b"//") {
            while j < n && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if bytes[j..].starts_with(b"/*") {
            let (next_j, added) = skip_block_comment(bytes, j);
            j = next_j;
            lines += added;
            continue;
        }
        let prev_ident = j > 0 && is_ident_byte(bytes[j - 1]);
        if !prev_ident && let Some((next_j, added, _)) = try_lex_raw_string(src_str, j) {
            j = next_j;
            lines += added;
            continue;
        }
        if bytes[j] == b'"' {
            let (next_j, added, _) = lex_quoted_string(src_str, j + 1);
            j = next_j;
            lines += added;
            continue;
        }
        if bytes[j] == b'\''
            && let Some(next_j) = try_skip_char_literal(src_str, j + 1)
        {
            j = next_j;
            continue;
        }
        match bytes[j] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            b'\n' => lines += 1,
            _ => {}
        }
        j += 1;
    }
    Some((j, lines))
}

fn try_lex_raw_string(src: &str, start: usize) -> Option<(usize, usize, String)> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut j = if bytes[start] == b'r' {
        start + 1
    } else if matches!(bytes[start], b'b' | b'c') && start + 1 < n && bytes[start + 1] == b'r' {
        start + 2
    } else {
        return None;
    };
    let mut hashes = 0usize;
    while j < n && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= n || bytes[j] != b'"' {
        return None;
    }
    let body_start = j + 1;
    let mut k = body_start;
    let mut lines = 0usize;
    while k < n {
        if bytes[k] == b'"'
            && k + 1 + hashes <= n
            && bytes[k + 1..k + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some((k + 1 + hashes, lines, src[body_start..k].to_string()));
        }
        if bytes[k] == b'\n' {
            lines += 1;
        }
        k += 1;
    }
    Some((n, lines, src[body_start..n].to_string()))
}

fn lex_quoted_string(src: &str, body_start: usize) -> (usize, usize, String) {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut j = body_start;
    let mut lines = 0usize;
    let mut out = String::new();
    while j < n && bytes[j] != b'"' {
        if bytes[j] == b'\\' && j + 1 < n {
            let next = bytes[j + 1];
            match next {
                b'\n' => {
                    lines += 1;
                    j += 2;
                    while j < n && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
                        if bytes[j] == b'\n' {
                            lines += 1;
                        }
                        j += 1;
                    }
                    continue;
                }
                b'\r' if j + 2 < n && bytes[j + 2] == b'\n' => {
                    lines += 1;
                    j += 3;
                    while j < n && matches!(bytes[j], b' ' | b'\t' | b'\r' | b'\n') {
                        if bytes[j] == b'\n' {
                            lines += 1;
                        }
                        j += 1;
                    }
                    continue;
                }
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'0' => out.push('\0'),
                b'\\' => out.push('\\'),
                b'"' => out.push('"'),
                b'\'' => out.push('\''),
                _ => {
                    out.push('\\');
                    out.push(next as char);
                }
            }
            j += 2;
            continue;
        }
        let ch = src[j..].chars().next().expect("valid utf-8");
        if ch == '\n' {
            lines += 1;
        }
        out.push(ch);
        j += ch.len_utf8();
    }
    let end = if j < n { j + 1 } else { n };
    (end, lines, out)
}

fn try_skip_char_literal(src: &str, body_start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let n = bytes.len();
    if body_start >= n || bytes[body_start] == b'\n' {
        return None;
    }
    if bytes[body_start] == b'\\' {
        let mut j = body_start + 2;
        while j < n && bytes[j] != b'\'' && bytes[j] != b'\n' {
            j += 1;
        }
        if j < n && bytes[j] == b'\'' {
            return Some(j + 1);
        }
        return None;
    }
    let ch = src[body_start..].chars().next()?;
    let after = body_start + ch.len_utf8();
    if after < n && bytes[after] == b'\'' {
        Some(after + 1)
    } else {
        None
    }
}

/// True when `text[start..end]` (`"vmmate"`) stands as a whole word, not inside a path, file name,
/// URL, identifier, or variable.
fn is_standalone_word(text: &str, start: usize, end: usize) -> bool {
    let bytes = text.as_bytes();
    if start > 0 {
        let prev = bytes[start - 1];
        if prev.is_ascii_alphanumeric()
            || matches!(
                prev,
                b'_' | b'.' | b'/' | b'\\' | b'~' | b'-' | b'@' | b':' | b'=' | b'$'
            )
        {
            return false;
        }
    }
    if end < bytes.len() {
        let next = bytes[end];
        if next.is_ascii_alphanumeric() || matches!(next, b'_' | b'/' | b'\\' | b'-' | b'@' | b'=')
        {
            return false;
        }
        if next == b':' && end + 1 < bytes.len() && matches!(bytes[end + 1], b':' | b'/') {
            return false;
        }
        if next == b'.' && end + 1 < bytes.len() && bytes[end + 1].is_ascii_lowercase() {
            return false;
        }
    }
    // Reject if the whitespace-delimited token is a URL.
    let tok_start = text[..start].rfind(char::is_whitespace).map_or(0, |p| {
        p + text[p..].chars().next().map_or(1, char::len_utf8)
    });
    let tok_end = text[end..]
        .find(char::is_whitespace)
        .map_or(text.len(), |p| end + p);
    !text[tok_start..tok_end].contains("://")
}

/// Recognise leading stderr/log program prefixes by position on the line.
/// In `vmmate-statusbar`, only bare `vmmate:` is exempted automatically; subcommand prefixes go
/// into [`EXCEPTIONS`].
fn is_prefix_at(text: &str, start: usize, end: usize, is_statusbar: bool) -> bool {
    let line_start = text[..start].rfind('\n').map_or(0, |p| p + 1);
    let before = text[line_start..start].trim_start_matches([' ', '\t']);
    let after = &text[end..];
    if before.is_empty() && after.starts_with(':') {
        return true;
    }
    if before == "[" && after.starts_with(':') {
        return true;
    }
    if !is_statusbar
        && before.is_empty()
        && let Some(rest) = after.strip_prefix(' ')
    {
        return STDERR_SUBPREFIXES.iter().any(|p| rest.starts_with(p));
    }
    false
}

/// Recognise CLI commands and usage text (never applied automatically in `vmmate-statusbar`).
fn is_command_at(text: &str, start: usize, end: usize) -> bool {
    let before = &text[..start];
    let after = &text[end..];

    // Token immediately after `vmmate `.
    if let Some(rest) = after.strip_prefix(' ') {
        let tok_end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ')' | ',' | ';' | ':' | ']')
            })
            .unwrap_or(rest.len());
        let tok = &rest[..tok_end];
        if INLINE_SUBCOMMANDS.contains(&tok) {
            return true;
        }
        // Usage lines: `USAGE: vmmate <subcmd>`, `usage: vmmate <subcmd>`, or indented `  vmmate <subcmd>`
        // inside a `USAGE:` block.
        let line_start = text[..start].rfind('\n').map_or(0, |p| p + 1);
        let line_before = &text[line_start..start];
        let trimmed = line_before.trim_start_matches([' ', '\t']);
        let is_usage_pos = trimmed == "USAGE:"
            || trimmed == "USAGE: "
            || trimmed == "usage:"
            || trimmed == "usage: "
            || line_before.ends_with("USAGE: ")
            || line_before.ends_with("usage: ")
            || (trimmed.is_empty()
                && line_before.len() >= 2
                && (text.contains("USAGE:") || text.contains("usage:")));
        if is_usage_pos && USAGE_SUBCOMMANDS.contains(&tok) {
            return true;
        }
    }

    // MCP registration command: `claude mcp add [--scope user] vmmate`.
    if before.ends_with("claude mcp add ") || before.ends_with("claude mcp add --scope user ") {
        return true;
    }

    // Prose naming the lowercase CLI command itself: "the vmmate command", "its vmmate command".
    if (before.ends_with("the ") || before.ends_with("its ")) && after.starts_with(" command") {
        return true;
    }

    false
}

struct Checker<'a> {
    exceptions: &'a [(&'a str, &'a str, &'a str)],
    used: Vec<bool>,
    findings: Vec<Finding>,
}

impl<'a> Checker<'a> {
    fn new(exceptions: &'a [(&'a str, &'a str, &'a str)]) -> Self {
        Self {
            exceptions,
            used: vec![false; exceptions.len()],
            findings: Vec::new(),
        }
    }

    /// Check one text value (a Rust string literal, doc line, plist/cask/compatdb value) for
    /// disallowed lowercase `vmmate` occurrences.
    fn check(&mut self, file: &str, line: usize, text: &str, is_statusbar: bool) {
        // A Rust literal that is exactly `"vmmate"` is an identifier (command, folder, key).
        if text == "vmmate" {
            return;
        }
        self.check_shown(file, line, text, is_statusbar);
    }

    /// [`Self::check`] for a value people see as it stands, where `vmmate` alone is a finding too.
    fn check_shown(&mut self, file: &str, line: usize, text: &str, is_statusbar: bool) {
        let mut search_from = 0usize;
        while let Some(rel_idx) = text[search_from..].find("vmmate") {
            let start = search_from + rel_idx;
            let end = start + "vmmate".len();
            search_from = end;

            if !is_standalone_word(text, start, end) {
                continue;
            }
            if is_prefix_at(text, start, end, is_statusbar) {
                continue;
            }
            if !is_statusbar && is_command_at(text, start, end) {
                continue;
            }

            // Check whether any exception entry for `file` encloses `[start..end]`.
            let mut exempted = false;
            for (idx, &(exc_file, snippet, _reason)) in self.exceptions.iter().enumerate() {
                if exc_file != file || snippet.is_empty() {
                    continue;
                }
                let mut from = 0usize;
                while let Some(pos) = text[from..].find(snippet) {
                    let s0 = from + pos;
                    let s1 = s0 + snippet.len();
                    if s0 <= start && end <= s1 {
                        self.used[idx] = true;
                        exempted = true;
                        break;
                    }
                    from = s0 + 1;
                }
                if exempted {
                    break;
                }
            }
            if exempted {
                continue;
            }

            self.findings.push(Finding {
                file: file.to_string(),
                line,
                snippet: excerpt(text, start, end),
            });
        }
    }
}

fn excerpt(text: &str, start: usize, end: usize) -> String {
    let mut lo = start.saturating_sub(35);
    while lo > 0 && !text.is_char_boundary(lo) {
        lo -= 1;
    }
    let mut hi = (end + 45).min(text.len());
    while hi < text.len() && !text.is_char_boundary(hi) {
        hi += 1;
    }
    text[lo..hi]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .map(|e| e.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name.contains("test") {
                continue;
            }
            out.push(path);
        }
    }
}

/// Extract display values from `scripts/package.sh`: plist `<string>` values for
/// `CFBundleName`, `CFBundleDisplayName`, `NSHumanReadableCopyright`, and `*UsageDescription`,
/// plus `-volname <arg>`.
fn extract_package_sh_display_values(src: &str) -> Vec<(usize, String)> {
    const PLIST_KEYS: &[&str] = &[
        "CFBundleName",
        "CFBundleDisplayName",
        "NSHumanReadableCopyright",
    ];
    let mut out = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        let lineno = idx + 1;
        // `<key>...</key><string>...</string>` on one line.
        if let Some(ks) = line.find("<key>")
            && let Some(ke_rel) = line[ks + 5..].find("</key>")
        {
            let key = &line[ks + 5..ks + 5 + ke_rel];
            let is_display = PLIST_KEYS.contains(&key) || key.ends_with("UsageDescription");
            if is_display && let Some(ss) = line[ks + 5 + ke_rel..].find("<string>") {
                let val_start = ks + 5 + ke_rel + ss + 8;
                if let Some(se_rel) = line[val_start..].find("</string>") {
                    out.push((lineno, line[val_start..val_start + se_rel].to_string()));
                }
            }
        }
        // `-volname <value>` (quoted or unquoted).
        if let Some(vs) = line.find("-volname ") {
            let rest = line[vs + "-volname ".len()..].trim_start();
            let val = if let Some(after_q) = rest.strip_prefix('"') {
                after_q
                    .find('"')
                    .map_or(after_q, |e| &after_q[..e])
                    .to_string()
            } else if let Some(after_q) = rest.strip_prefix('\'') {
                after_q
                    .find('\'')
                    .map_or(after_q, |e| &after_q[..e])
                    .to_string()
            } else {
                rest.split_whitespace().next().unwrap_or("").to_string()
            };
            if !val.is_empty() {
                out.push((lineno, val));
            }
        }
    }
    out
}

/// The `echo "..."` lines of the block of `scripts/package.sh` that writes `Resources/NOTICES`.
fn extract_package_sh_notices(src: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = src.lines().collect();
    let Some(end) = lines
        .iter()
        .position(|l| l.trim() == r#"} > "$C/Resources/NOTICES""#)
    else {
        return Vec::new();
    };
    let start = lines[..end]
        .iter()
        .rposition(|l| *l == "  {")
        .unwrap_or(end);
    (start..end)
        .filter_map(|i| {
            let text = lines[i].trim().strip_prefix("echo \"")?.strip_suffix('"')?;
            Some((i + 1, text.to_string()))
        })
        .collect()
}

/// Extract `name "..."` display values from `packaging/homebrew/vmmate.rb.in`.
fn extract_cask_names(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("name \"")
            && let Some(end) = rest.find('"')
        {
            out.push((idx + 1, rest[..end].to_string()));
        }
    }
    out
}

/// Minimal std-only JSON parser to extract `"note"`, `"notes"`, and `"game_failure"` strings
/// with 1-based line numbers from `compatdb.json`.
enum JsonVal {
    Str(usize, String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
    Other,
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    i: usize,
    line: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            i: 0,
            line: 1,
        }
    }

    fn skip_ws(&mut self) {
        while self.i < self.bytes.len() && self.bytes[self.i].is_ascii_whitespace() {
            if self.bytes[self.i] == b'\n' {
                self.line += 1;
            }
            self.i += 1;
        }
    }

    fn parse_value(&mut self) -> JsonVal {
        self.skip_ws();
        let b = *self.bytes.get(self.i).expect("unexpected JSON EOF");
        match b {
            b'"' => {
                let ln = self.line;
                JsonVal::Str(ln, self.parse_string())
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_ws();
                    if self.bytes.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return JsonVal::Arr(items);
                    }
                    items.push(self.parse_value());
                    self.skip_ws();
                    if self.bytes.get(self.i) == Some(&b',') {
                        self.i += 1;
                    }
                }
            }
            b'{' => {
                self.i += 1;
                let mut fields = Vec::new();
                loop {
                    self.skip_ws();
                    if self.bytes.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return JsonVal::Obj(fields);
                    }
                    let key = self.parse_string();
                    self.skip_ws();
                    assert_eq!(self.bytes.get(self.i), Some(&b':'), "expected ':' in JSON");
                    self.i += 1;
                    let val = self.parse_value();
                    fields.push((key, val));
                    self.skip_ws();
                    if self.bytes.get(self.i) == Some(&b',') {
                        self.i += 1;
                    }
                }
            }
            _ => {
                while self.i < self.bytes.len()
                    && !self.bytes[self.i].is_ascii_whitespace()
                    && !matches!(self.bytes[self.i], b',' | b']' | b'}')
                {
                    self.i += 1;
                }
                JsonVal::Other
            }
        }
    }

    fn parse_string(&mut self) -> String {
        self.skip_ws();
        assert_eq!(self.bytes.get(self.i), Some(&b'"'), "expected '\"' in JSON");
        self.i += 1;
        let mut out = String::new();
        while self.i < self.bytes.len() {
            let b = self.bytes[self.i];
            if b == b'"' {
                self.i += 1;
                return out;
            }
            if b == b'\\' {
                self.i += 1;
                let esc = *self.bytes.get(self.i).expect("truncated JSON escape");
                self.i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = &self.src[self.i..self.i + 4];
                        self.i += 4;
                        let code = u32::from_str_radix(hex, 16).expect("valid \\uXXXX");
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                    other => out.push(other as char),
                }
                continue;
            }
            let ch = self.src[self.i..].chars().next().expect("valid utf-8");
            if ch == '\n' {
                self.line += 1;
            }
            out.push(ch);
            self.i += ch.len_utf8();
        }
        panic!("unterminated JSON string");
    }
}

fn collect_compatdb_notes(val: &JsonVal, out: &mut Vec<(usize, String)>) {
    match val {
        JsonVal::Obj(fields) => {
            for (k, v) in fields {
                if matches!(k.as_str(), "note" | "notes" | "game_failure") {
                    match v {
                        JsonVal::Str(ln, s) => out.push((*ln, s.clone())),
                        JsonVal::Arr(items) => {
                            for item in items {
                                if let JsonVal::Str(ln, s) = item {
                                    out.push((*ln, s.clone()));
                                }
                            }
                        }
                        _ => collect_compatdb_notes(v, out),
                    }
                } else {
                    collect_compatdb_notes(v, out);
                }
            }
        }
        JsonVal::Arr(items) => {
            for item in items {
                collect_compatdb_notes(item, out);
            }
        }
        JsonVal::Str(_, _) | JsonVal::Other => {}
    }
}

/// Yield `(1-based line number, prose text)` from Markdown, skipping fenced code blocks
/// (```` ``` ```` or `~~~`) and inline code spans (`` `...` ``), and unescaping `\|` table pipes.
fn extract_markdown_prose(src: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some((fch, flen)) = fence {
            let count = trimmed.bytes().take_while(|&b| b == fch).count();
            if count >= flen && trimmed[count..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(&first) = trimmed.as_bytes().first()
            && matches!(first, b'`' | b'~')
        {
            let count = trimmed.bytes().take_while(|&b| b == first).count();
            if count >= 3 {
                fence = Some((first, count));
                continue;
            }
        }
        let plain = strip_inline_code(line).replace("\\|", "|");
        out.push((idx + 1, plain));
    }
    out
}

fn strip_inline_code(line: &str) -> String {
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut i = 0usize;
    let mut out = String::with_capacity(n);
    while i < n {
        if bytes[i] == b'`' {
            let mut ticks = 0usize;
            while i + ticks < n && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let delim = &line[i..i + ticks];
            if let Some(close_rel) = line[i + ticks..].find(delim) {
                i = i + ticks + close_rel + ticks;
                continue;
            }
        }
        let ch = line[i..].chars().next().expect("valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn user_doc_paths(root: &Path) -> Vec<String> {
    let mut docs: BTreeSet<String> = USER_DOCS.iter().map(|s| (*s).to_string()).collect();
    let agents_dir = root.join("docs/agents");
    let mut agent_count = 0usize;
    for entry in std::fs::read_dir(&agents_dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", agents_dir.display()))
    {
        let path = entry.expect("dir entry").path();
        if path.extension().is_some_and(|e| e == "md") {
            let rel = path
                .strip_prefix(root)
                .expect("under root")
                .to_string_lossy()
                .replace('\\', "/");
            docs.insert(rel);
            agent_count += 1;
        }
    }
    assert!(agent_count > 0, "expected docs/agents/*.md files");
    docs.into_iter().collect()
}

#[test]
fn product_name_is_vmmate_everywhere_a_person_reads_it() {
    let root = repo_root();
    let mut checker = Checker::new(EXCEPTIONS);

    // 1. Guarded Rust crates (including baserefresh.rs).
    let mut saw_baserefresh = false;
    for &crate_name in GUARDED_CRATES {
        let src_dir = root.join("crates").join(crate_name).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        assert!(
            !files.is_empty(),
            "no source files found under {}",
            src_dir.display()
        );
        let is_statusbar = crate_name == "vmmate-statusbar";
        for path in files {
            let rel = path
                .strip_prefix(&root)
                .expect("under root")
                .to_string_lossy()
                .replace('\\', "/");
            if rel == "crates/vmmate/src/baserefresh.rs" {
                saw_baserefresh = true;
            }
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            for (ln, lit) in lex_rust_literals(&src) {
                checker.check(&rel, ln, &lit, is_statusbar);
            }
        }
    }
    assert!(
        saw_baserefresh,
        "expected crates/vmmate/src/baserefresh.rs to be scanned"
    );

    // 2. scripts/package.sh plist display values and volume name.
    let pkg_rel = "scripts/package.sh";
    let pkg_src = std::fs::read_to_string(root.join(pkg_rel)).expect("read scripts/package.sh");
    let pkg_vals = extract_package_sh_display_values(&pkg_src);
    assert!(
        pkg_vals.len() >= 5,
        "expected >= 5 display/volume values in {pkg_rel}, found {}",
        pkg_vals.len()
    );
    for (ln, val) in pkg_vals {
        checker.check_shown(pkg_rel, ln, &val, true);
    }

    // The NOTICES text package.sh writes: About VMMate shows its first lines.
    let notices = extract_package_sh_notices(&pkg_src);
    assert!(
        notices.len() >= 10 && notices[0].1.ends_with(": licences"),
        "expected the NOTICES text in {pkg_rel}, found {notices:?}"
    );
    for (ln, val) in notices {
        checker.check_shown(pkg_rel, ln, &val, true);
    }

    // 3. packaging/homebrew/vmmate.rb.in cask name.
    let cask_rel = "packaging/homebrew/vmmate.rb.in";
    let cask_src =
        std::fs::read_to_string(root.join(cask_rel)).expect("read packaging/homebrew/vmmate.rb.in");
    let cask_names = extract_cask_names(&cask_src);
    assert!(!cask_names.is_empty(), "expected cask name in {cask_rel}");
    for (ln, val) in cask_names {
        checker.check_shown(cask_rel, ln, &val, true);
    }

    // 4. crates/vmmate-compatdb/data/compatdb.json notes.
    let db_rel = "crates/vmmate-compatdb/data/compatdb.json";
    let db_src = std::fs::read_to_string(root.join(db_rel)).expect("read compatdb.json");
    let parsed = JsonParser::new(&db_src).parse_value();
    let mut notes = Vec::new();
    collect_compatdb_notes(&parsed, &mut notes);
    assert!(!notes.is_empty(), "expected notes in {db_rel}");
    for (ln, note) in notes {
        checker.check(db_rel, ln, &note, true);
    }

    // 5. User-facing docs outside code spans and code fences.
    for rel in user_doc_paths(&root) {
        let src =
            std::fs::read_to_string(root.join(&rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        for (ln, prose) in extract_markdown_prose(&src) {
            checker.check(&rel, ln, &prose, false);
        }
    }

    // Report any violations or stale exception entries.
    let mut errors = Vec::new();
    for f in &checker.findings {
        errors.push(format!("{}:{}: {}", f.file, f.line, f.snippet));
    }
    for (idx, &(file, snippet, reason)) in EXCEPTIONS.iter().enumerate() {
        if !checker.used[idx] {
            errors.push(format!(
                "stale exception in EXCEPTIONS[{idx}]: ({file:?}, {snippet:?}) — {reason}"
            ));
        }
    }
    assert!(
        errors.is_empty(),
        "lowercase `vmmate` product-name violations ({} finding(s), {} total error(s)):\n{}",
        checker.findings.len(),
        errors.len(),
        errors.join("\n")
    );
}

#[test]
fn lexer_collects_normal_raw_and_byte_strings_and_skips_noise() {
    let src = r###"
// comment mentioning "vmmate"
/* nested /* block "vmmate" */ comment "vmmate" */
fn demo<'a>(_c: char, _q: char, _b: u8) -> &'a str {
    let _c1 = 'v';
    let _c2 = '\'';
    let _c3 = '"';
    let _b1 = b'"';
    let _normal = "normal vmmate";
    let _raw = r#"raw "vmmate" text"#;
    let _bytes = b"byte vmmate";
    let _raw_bytes = br##"raw byte vmmate"##;
    let _continued = "line one \
        vmmate two";
    "end"
}
#[cfg(test)]
fn helper_before_mod() {
    let _kept = "helper vmmate";
}
#[cfg(test)]
mod tests {
    const IGNORED: &str = "ignored in cfg test mod vmmate";
}
"###;
    let lits = lex_rust_literals(src);
    let texts: Vec<&str> = lits.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "normal vmmate",
            "raw \"vmmate\" text",
            "byte vmmate",
            "raw byte vmmate",
            "line one vmmate two",
            "end",
            "helper vmmate",
        ]
    );
}

#[test]
fn matcher_flags_prose_and_allows_identifiers_prefixes_and_commands() {
    let scan = |file: &str, text: &str, is_statusbar: bool| -> Vec<Finding> {
        let mut checker = Checker::new(&[]);
        checker.check(file, 1, text, is_statusbar);
        checker.findings
    };

    // Positive cases (must be flagged).
    assert_eq!(scan("a.rs", "vmmate can't start yet", false).len(), 1);
    assert_eq!(scan("a.rs", "Add vmmate to PATH", false).len(), 1);
    assert_eq!(scan("a.rs", "vmmate's data folder", false).len(), 1);
    assert_eq!(scan("a.rs", "Open vmmate.", false).len(), 1);
    assert_eq!(scan("a.rs", "your vmmate home folder", false).len(), 1);
    assert_eq!(scan("a.rs", "vmmate apps are ready", false).len(), 1);
    // Prefix at start is allowed, but prose later in the same string must still fail.
    assert_eq!(
        scan("a.rs", "vmmate apps: no app in vmmate's app list", false).len(),
        1
    );
    // In vmmate-statusbar, commands are NOT exempted automatically.
    assert_eq!(
        scan(
            "crates/vmmate-statusbar/src/cli.rs",
            "run vmmate setup windows",
            true
        )
        .len(),
        1
    );
    assert_eq!(
        scan(
            "crates/vmmate-statusbar/src/copy.rs",
            "use the vmmate command",
            true
        )
        .len(),
        1
    );

    // Negative cases (must NOT be flagged).
    assert!(scan("a.rs", "VMMate can't start yet", false).is_empty());
    assert!(scan("a.rs", "vmmate", false).is_empty());
    assert!(scan("a.rs", "~/.vmmate/logs/vmmate-present", false).is_empty());
    assert!(scan("a.rs", "/Applications/vmmate.app", false).is_empty());
    assert!(scan("a.rs", r"C:\vmmate\staged\vmmate\helper.exe", false).is_empty());
    assert!(scan("a.rs", "https://vmmate.dev/releases", false).is_empty());
    assert!(scan("a.rs", "VMMATE_HOME and vmmate_brand::NAME", false).is_empty());
    assert!(scan("a.rs", "vmmate: failed to start", false).is_empty());
    assert!(scan("a.rs", "\n[vmmate: report cut]\n", false).is_empty());
    assert!(scan("a.rs", "vmmate controller: idle, exiting", false).is_empty());
    assert!(scan("a.rs", "run `vmmate setup windows` first", false).is_empty());
    assert!(scan("a.rs", "claude mcp add vmmate -- /bin/vmmate mcp", false).is_empty());
    assert!(scan("a.rs", "Open Terminal to use the vmmate command.", false).is_empty());
    assert!(
        scan(
            "a.rs",
            "USAGE:\n  vmmate home  Print the data folder\n  vmmate tools  Print tools",
            false
        )
        .is_empty()
    );
}

#[test]
fn shown_values_are_flagged_when_they_are_only_the_lowercase_name() {
    assert_eq!(vmmate_brand::NAME, "VMMate");
    let mut checker = Checker::new(&[]);
    checker.check_shown("a.sh", 1, "vmmate", true);
    checker.check_shown("a.sh", 2, "VMMate", true);
    assert_eq!(checker.findings.len(), 1);
    let sh = "x\n  {\n    echo \"vmmate 1: licences\"\n    cat f\n  } > \"$C/Resources/NOTICES\"\n";
    assert_eq!(
        extract_package_sh_notices(sh),
        vec![(3, "vmmate 1: licences".to_string())]
    );
}

#[test]
fn exception_table_is_scoped_and_detects_stale_entries() {
    let exc = &[("a.rs", "d3d12 vmmate: ok", "switch value")];

    // Matching snippet marks the exception used and produces no finding.
    let mut checker = Checker::new(exc);
    checker.check("a.rs", 1, "d3d12 vmmate: ok", false);
    assert!(checker.findings.is_empty());
    assert_eq!(checker.used, vec![true]);

    // A second lowercase `vmmate` outside the snippet in the SAME string is still caught.
    let mut checker = Checker::new(exc);
    checker.check("a.rs", 1, "d3d12 vmmate: ok in vmmate's engine", false);
    assert_eq!(checker.findings.len(), 1);
    assert_eq!(checker.used, vec![true]);

    // When the string no longer matches, the exception stays unused (stale).
    let mut checker = Checker::new(exc);
    checker.check("a.rs", 1, "VMMate works", false);
    assert!(checker.findings.is_empty());
    assert_eq!(checker.used, vec![false]);
}

#[test]
fn markdown_extractor_skips_code_spans_and_fences() {
    let md = "\
Prose with vmmate here.
Inline `vmmate` and ``vmmate setup`` skipped, but vmmate outside stays.
```sh
vmmate mcp
```
~~~
vmmate inside tilde fence
~~~
After fence: VMMate only, table (vmmate\\|wine).
";
    let prose = extract_markdown_prose(md);
    assert_eq!(prose.len(), 3);
    assert_eq!(prose[0], (1, "Prose with vmmate here.".to_string()));
    assert_eq!(
        prose[1],
        (
            2,
            "Inline  and  skipped, but vmmate outside stays.".to_string()
        )
    );
    assert_eq!(
        prose[2],
        (
            9,
            "After fence: VMMate only, table (vmmate|wine).".to_string()
        )
    );
}
