//! Curated MCP tool list (`CORE`), `more_tools` discovery/dispatch indirection, and MCP tool
//! annotations wired from `packaging/agents/annotations.json`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

use crate::error::{Error, Result};

/// Environment variable selecting the `tools/list` mode (`core` default, or `all`).
pub const TOOLS_ENV: &str = "VMMATE_MCP_TOOLS";

/// Maximum description length for a core tool (except `run_windows_program`, which keeps its own).
pub const CORE_DESC_MAX: usize = 220;
/// Maximum description length for a listed argument in `CORE`.
pub const CORE_ARG_DESC_MAX: usize = 90;
/// Maximum summary length for a non-core tool listed by `more_tools {}`.
const SUMMARY_MAX: usize = 140;

static LIST_ALL: OnceLock<bool> = OnceLock::new();

/// One entry in the default short MCP catalogue ([`CORE`]).
pub struct Core {
    /// Tool name in [`crate::mcp::tools`].
    pub name: &'static str,
    /// Short description (<= 220 chars); `None` keeps the tool's full description.
    pub description: Option<&'static str>,
    /// `(property_name, short_description)` pairs kept in the listed `inputSchema` (<= 90 chars).
    pub args: &'static [(&'static str, &'static str)],
}

/// The default short MCP tool list, in order.
pub const CORE: &[Core] = &[
    Core {
        name: "run_windows_program",
        description: None,
        args: &[
            ("path", "Mac path or C:\\ path (with env)"),
            ("program", "Relative program in folder, e.g. bin/app.exe"),
            ("folder", "Copy whole folder (default false)"),
            ("args", "Arguments"),
            ("env", "Reuse this env"),
            ("stdin", "CLI input"),
            ("timeout_ms", "CLI max ms (default 45000)"),
            ("show", "Show on Mac (default false)"),
            ("anyway", "Start despite cannot_run"),
        ],
    },
    Core {
        name: "status",
        description: Some("Run state, exit code, gaps, and usage."),
        args: &[("env", "Env (omit for all)")],
    },
    Core {
        name: "windows",
        description: Some("List visible top-level windows of a running env (never starts it)."),
        args: &[("env", "Env")],
    },
    Core {
        name: "wait_window",
        description: Some(
            "Wait for a window in a running env to appear or close (never starts it).",
        ),
        args: &[
            ("env", "Env"),
            ("title", "Title substring"),
            ("class", "Window class"),
            ("gone", "Wait for close"),
            ("timeout_ms", "Max ms"),
        ],
    },
    Core {
        name: "screenshot",
        description: Some("Capture a window in a running env as PNG (client coords match click)."),
        args: &[("env", "Env"), ("hwnd", "HWND")],
    },
    Core {
        name: "find",
        description: Some("Find input controls by visible label in a running env."),
        args: &[("env", "Env"), ("hwnd", "HWND"), ("label", "Label text")],
    },
    Core {
        name: "controls",
        description: Some("List child controls of a window in a running env."),
        args: &[("env", "Env"), ("hwnd", "HWND")],
    },
    Core {
        name: "click",
        description: Some("Click a window or control at x,y or centre. Async unless sync."),
        args: &[
            ("env", "Env"),
            ("hwnd", "HWND"),
            ("x", "Client x"),
            ("y", "Client y"),
            ("sync", "Wait for app"),
        ],
    },
    Core {
        name: "type",
        description: Some("Type text into a control. Async unless sync."),
        args: &[
            ("env", "Env"),
            ("hwnd", "HWND"),
            ("text", "Text"),
            ("sync", "Wait for app"),
        ],
    },
    Core {
        name: "key",
        description: Some("Press a key or chord (enter, ctrl+s, alt+f4). Async unless sync."),
        args: &[
            ("env", "Env"),
            ("hwnd", "HWND"),
            ("key", "Key or chord"),
            ("sync", "Wait for app"),
        ],
    },
    Core {
        name: "set_text",
        description: Some("Set a control's text (WM_SETTEXT)."),
        args: &[("env", "Env"), ("hwnd", "HWND"), ("text", "New text")],
    },
    Core {
        name: "get_text",
        description: Some("Read a control's text (WM_GETTEXT) in a running env."),
        args: &[("env", "Env"), ("hwnd", "HWND")],
    },
    Core {
        name: "read_text",
        description: Some("Read custom-painted text in a window of a running env."),
        args: &[("env", "Env"), ("hwnd", "HWND")],
    },
    Core {
        name: "menus",
        description: Some("Read a window's menu bar in a running env."),
        args: &[("env", "Env"), ("hwnd", "HWND")],
    },
    Core {
        name: "menu",
        description: Some("Invoke a menu item by path (\"File > Save\")."),
        args: &[("env", "Env"), ("hwnd", "HWND"), ("path", "Menu path")],
    },
    Core {
        name: "close",
        description: Some("Close a window (WM_CLOSE)."),
        args: &[("env", "Env"), ("hwnd", "HWND")],
    },
    Core {
        name: "launch",
        description: Some("Start a Windows GUI program (C:\\ path)."),
        args: &[
            ("env", "Env"),
            ("exe", "C:\\ path"),
            ("args", "Arguments"),
            ("display", "headless or desktop"),
        ],
    },
    Core {
        name: "run",
        description: Some("Run a CLI program to exit; returns output and exit_code."),
        args: &[
            ("env", "Env"),
            ("exe", "C:\\ path"),
            ("args", "Arguments"),
            ("stdin", "Console input"),
            ("timeout_ms", "Max ms"),
        ],
    },
    Core {
        name: "stop",
        description: Some("Stop an environment's app and engine processes."),
        args: &[("env", "Env")],
    },
    Core {
        name: "install",
        description: Some("Copy a Mac file or folder into C:\\vmmate\\install."),
        args: &[("env", "Env"), ("path", "Mac path")],
    },
    Core {
        name: "installed_programs",
        description: Some("List programs an installer added (C:\\ paths for launch)."),
        args: &[("env", "Env")],
    },
    Core {
        name: "collect_artifacts",
        description: Some(
            "Copy files out of an env (C:\\ paths; needs person's yes on their env).",
        ),
        args: &[("env", "Env"), ("paths", "C:\\ file paths")],
    },
    Core {
        name: "run_log",
        description: Some("Read engine log tail, run record, and gaps."),
        args: &[("env", "Env")],
    },
    Core {
        name: "compat_verdict",
        description: Some("Check whether a Windows title or Mac file works in VMMate."),
        args: &[("title", "App title"), ("path", "Mac file path")],
    },
    Core {
        name: "present",
        description: Some("Show a headless env's windows on this Mac for the person."),
        args: &[("env", "Env")],
    },
    Core {
        name: "env_list",
        description: Some("List environments and live runs."),
        args: &[],
    },
    Core {
        name: "env_reset",
        description: Some("Stop and re-clone an environment from its base."),
        args: &[("env", "Env")],
    },
    Core {
        name: "env_destroy",
        description: Some("Stop and delete an environment."),
        args: &[("env", "Env")],
    },
    Core {
        name: "share_request",
        description: Some(
            "Ask the person to share a Mac folder, allow internet access, or let agents use their environment (person approval required).",
        ),
        args: &[
            (
                "kind",
                "source, mapped, internet, use, lan, inbound, or device (person approval)",
            ),
            ("path", "Mac path (source/mapped)"),
            ("env", "Env (mapped/internet/use/device)"),
            ("mode", "ro or rw"),
            ("as", "Drive D:..Y: or folder"),
            ("reason", "Why (shown to user)"),
        ],
    },
    Core {
        name: "share_list",
        description: Some("List shared Mac folders, devices, and pending requests."),
        args: &[],
    },
    Core {
        name: "more_tools",
        description: Some("List extra tools, inspect full schemas, or call any tool."),
        args: &[
            ("tool", "Tool name"),
            ("args", "Arguments (omit to inspect)"),
        ],
    },
];

/// Parse a `core` / `all` mode value.
pub fn parse_mode(raw: &str) -> std::result::Result<bool, String> {
    match raw {
        "core" => Ok(false),
        "all" => Ok(true),
        other => Err(format!(
            "unknown tools mode {other:?}: use \"core\" or \"all\""
        )),
    }
}

/// Set the process-wide `tools/list` mode from an optional `--tools` CLI flag or
/// `VMMATE_MCP_TOOLS` (defaults to `core`).
pub fn init_mode(cli_flag: Option<&str>) -> std::result::Result<bool, String> {
    let raw = match cli_flag {
        Some(v) => Some(v.to_string()),
        None => vmmate_brand::var(TOOLS_ENV).ok(),
    };
    let all = match raw.as_deref() {
        None => false,
        Some(v) => parse_mode(v)?,
    };
    let _ = LIST_ALL.set(all);
    Ok(all)
}

/// Whether `tools/list` serves the full catalogue (`true`) or [`CORE`] (`false`, default).
pub fn list_all() -> bool {
    LIST_ALL.get().copied().unwrap_or(false)
}

/// Parsed tool annotations from `packaging/agents/annotations.json` (parsed once, never panics).
fn annotations() -> &'static HashMap<String, Value> {
    static MAP: OnceLock<HashMap<String, Value>> = OnceLock::new();
    MAP.get_or_init(|| {
        let raw = include_str!("../../../packaging/agents/annotations.json");
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| v.get("tools")?.as_object().cloned())
            .map(|o| o.into_iter().collect())
            .unwrap_or_default()
    })
}

/// Attach `title` and `annotations` from `packaging/agents/annotations.json` when an entry exists.
fn attach_annotations(mut tool: Value) -> Value {
    if let Some(name) = tool.get("name").and_then(Value::as_str).map(str::to_string)
        && let Some(ann) = annotations().get(&name)
        && let Some(obj) = tool.as_object_mut()
    {
        if let Some(title) = ann.get("title") {
            obj.insert("title".into(), title.clone());
        }
        obj.insert("annotations".into(), ann.clone());
    }
    tool
}

/// Build the short schema for one [`Core`] entry derived from its full tool definition.
/// Emits `"additionalProperties": false` only when every property of the full schema is listed,
/// so validating clients do not reject real arguments hidden from the short list.
fn build_core_tool(full: &Value, spec: &Core) -> Value {
    let desc = match spec.description {
        Some(d) => Value::String(d.to_string()),
        None => full["description"].clone(),
    };
    let full_schema = &full["inputSchema"];
    let full_props = full_schema["properties"].as_object();
    let mut props = Map::new();
    for &(arg_name, arg_desc) in spec.args {
        let mut p = full_props
            .and_then(|fp| fp.get(arg_name))
            .cloned()
            .unwrap_or_else(|| json!({"type": "string"}));
        if let Some(obj) = p.as_object_mut() {
            obj.insert("description".into(), Value::String(arg_desc.to_string()));
        }
        props.insert(arg_name.to_string(), p);
    }
    let required = full_schema
        .get("required")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let all_listed = full_props.is_none_or(|fp| fp.keys().all(|k| props.contains_key(k)));
    let mut schema = Map::new();
    schema.insert("type".into(), json!("object"));
    schema.insert("properties".into(), Value::Object(props));
    schema.insert("required".into(), required);
    if all_listed {
        schema.insert("additionalProperties".into(), json!(false));
    }
    attach_annotations(json!({
        "name": spec.name,
        "description": desc,
        "inputSchema": Value::Object(schema),
    }))
}

/// Listed tools for `tools/list` and `vmmate tools`: either [`CORE`] (`all == false`, default)
/// or every tool (`all == true`), each with `title` and `annotations`.
pub fn listed(all: bool) -> Vec<Value> {
    let full = crate::mcp::tools();
    if all {
        return full.into_iter().map(attach_annotations).collect();
    }
    let by_name: HashMap<String, Value> = full
        .into_iter()
        .filter_map(|t| {
            let name = t.get("name")?.as_str()?.to_string();
            Some((name, t))
        })
        .collect();
    CORE.iter()
        .filter_map(|spec| by_name.get(spec.name).map(|f| build_core_tool(f, spec)))
        .collect()
}

/// Unwrap a `more_tools` call carrying both `tool` (not `"more_tools"`) and an object `args`
/// into the inner tool name and arguments so access control, arrival hooks, preboot targeting,
/// `rt.enter`, and recipe cancellation treat it identically to a direct call.
pub fn unwrap_call<'a>(name: &'a str, args: &'a Value) -> (Cow<'a, str>, Cow<'a, Value>) {
    if name == "more_tools"
        && let Some(inner) = args.get("tool").and_then(Value::as_str)
        && inner != "more_tools"
        && let Some(inner_args) = args.get("args").filter(|v| v.is_object())
    {
        return (Cow::Borrowed(inner), Cow::Borrowed(inner_args));
    }
    (Cow::Borrowed(name), Cow::Borrowed(args))
}

/// First sentence of `desc`, capped at [`SUMMARY_MAX`] characters.
fn first_sentence(desc: &str) -> String {
    let trimmed = desc.trim();
    let end = trimmed
        .find(". ")
        .map(|i| i + 1)
        .or_else(|| trimmed.find("? ").map(|i| i + 1))
        .or_else(|| trimmed.find("! ").map(|i| i + 1))
        .unwrap_or(trimmed.len());
    let sentence = &trimmed[..end];
    if sentence.chars().count() <= SUMMARY_MAX {
        return sentence.to_string();
    }
    let mut out: String = sentence.chars().take(SUMMARY_MAX - 3).collect();
    out.push_str("...");
    out
}

/// Handle `more_tools` discovery (no `tool`) and schema inspection (`tool` without `args`).
/// Calls with both `tool` and `args` are unwrapped before dispatch via [`unwrap_call`]; a
/// self-call (`tool: "more_tools"`) reaches here and is refused.
pub fn more_tools(a: &Value) -> Result<Value> {
    let tool = a.get("tool").and_then(Value::as_str);
    let has_args = a.get("args").is_some_and(|v| !v.is_null());
    match (tool, has_args) {
        (None, true) => Err(Error::InvalidArgument(
            "more_tools: `args` requires `tool`".into(),
        )),
        (None, false) => {
            let core_names: Vec<&str> = CORE.iter().map(|c| c.name).collect();
            let extra: Vec<Value> = crate::mcp::tools()
                .into_iter()
                .filter_map(|t| {
                    let name = t.get("name")?.as_str()?;
                    if core_names.contains(&name) {
                        return None;
                    }
                    let desc = t.get("description").and_then(Value::as_str).unwrap_or("");
                    Some(json!({
                        "name": name,
                        "summary": first_sentence(desc),
                    }))
                })
                .collect();
            Ok(json!({
                "tools": extra,
                "next": "Call more_tools with `tool` to see its full description and inputSchema, or with `tool` and `args` to run it.",
            }))
        }
        (Some("more_tools"), _) => Err(Error::InvalidArgument(
            "more_tools cannot call or inspect itself".into(),
        )),
        (Some(name), true) => {
            // Only reached if `args` was not a JSON object (unwrap_call skips non-objects).
            Err(Error::InvalidArgument(format!(
                "more_tools: `args` for {name:?} must be a JSON object"
            )))
        }
        (Some(name), false) => {
            let found = crate::mcp::tools()
                .into_iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
                .ok_or_else(|| Error::InvalidArgument(format!("unknown tool {name:?}")))?;
            Ok(json!({
                "tool": found["name"],
                "description": found["description"],
                "inputSchema": found["inputSchema"],
                "next": "Call more_tools with `tool` and `args` to run it (or call it directly if it is in the core list).",
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_order_and_size_budget() {
        let want = [
            "run_windows_program",
            "status",
            "windows",
            "wait_window",
            "screenshot",
            "find",
            "controls",
            "click",
            "type",
            "key",
            "set_text",
            "get_text",
            "read_text",
            "menus",
            "menu",
            "close",
            "launch",
            "run",
            "stop",
            "install",
            "installed_programs",
            "collect_artifacts",
            "run_log",
            "compat_verdict",
            "present",
            "env_list",
            "env_reset",
            "env_destroy",
            "share_request",
            "share_list",
            "more_tools",
        ];
        let got: Vec<&str> = CORE.iter().map(|c| c.name).collect();
        assert_eq!(got, want);

        let core_list = listed(false);
        let got_listed: Vec<&str> = core_list
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(got_listed, want);

        let serialized = serde_json::to_string(&core_list).unwrap();
        assert!(
            serialized.len() < 16_000,
            "serialized core tool list is {} bytes (must be < 16000)",
            serialized.len()
        );
    }

    #[test]
    fn core_entries_match_full_schemas_and_limits() {
        let full = crate::mcp::tools();
        let by_name: HashMap<&str, &Value> = full
            .iter()
            .map(|t| (t["name"].as_str().unwrap(), t))
            .collect();

        for spec in CORE {
            let full_tool = by_name
                .get(spec.name)
                .unwrap_or_else(|| panic!("core tool {} missing from mcp::tools()", spec.name));
            if let Some(d) = spec.description {
                assert!(
                    d.chars().count() <= CORE_DESC_MAX,
                    "{}: description {} chars > {CORE_DESC_MAX}",
                    spec.name,
                    d.chars().count()
                );
            }
            let full_props = full_tool["inputSchema"]["properties"].as_object().unwrap();
            for &(arg_name, arg_desc) in spec.args {
                assert!(
                    full_props.contains_key(arg_name),
                    "{}: core arg {arg_name:?} not in full schema",
                    spec.name
                );
                assert!(
                    arg_desc.chars().count() <= CORE_ARG_DESC_MAX,
                    "{}.{}: arg description {} chars > {CORE_ARG_DESC_MAX}",
                    spec.name,
                    arg_name,
                    arg_desc.chars().count()
                );
            }
            // Required arguments from the full schema must all be shown in core.
            let shown: Vec<&str> = spec.args.iter().map(|(k, _)| *k).collect();
            for req in full_tool["inputSchema"]["required"].as_array().unwrap() {
                let r = req.as_str().unwrap();
                assert!(
                    shown.contains(&r),
                    "{}: required arg {r:?} missing from CORE",
                    spec.name
                );
            }
        }

        // Listed core schemas preserve required, types, and enums; `additionalProperties: false`
        // appears only when every property of the full schema is listed.
        let mut saw_complete = false;
        let mut saw_partial = false;
        for t in listed(false) {
            let name = t["name"].as_str().unwrap();
            let full_tool = by_name[name];
            assert_eq!(
                t["inputSchema"]["required"], full_tool["inputSchema"]["required"],
                "{name}"
            );
            let props = t["inputSchema"]["properties"].as_object().unwrap();
            let full_props = full_tool["inputSchema"]["properties"].as_object().unwrap();
            let all_listed = full_props.keys().all(|k| props.contains_key(k));
            if all_listed {
                saw_complete = true;
                assert_eq!(
                    t["inputSchema"].get("additionalProperties"),
                    Some(&json!(false)),
                    "{name}: complete schema must set additionalProperties: false"
                );
            } else {
                saw_partial = true;
                assert!(
                    t["inputSchema"].get("additionalProperties").is_none(),
                    "{name}: partial schema must omit additionalProperties"
                );
            }
            for (k, v) in props {
                assert_eq!(v["type"], full_props[k]["type"], "{name}.{k} type");
                assert_eq!(v.get("enum"), full_props[k].get("enum"), "{name}.{k} enum");
            }
        }
        assert!(
            saw_complete && saw_partial,
            "CORE should contain both complete and partial schemas"
        );
    }

    #[test]
    fn annotations_present_for_all_tools() {
        for all in [false, true] {
            for t in listed(all) {
                let name = t["name"].as_str().unwrap();
                assert!(
                    t.get("title")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty()),
                    "{name}: missing title (all={all})"
                );
                let ann = t
                    .get("annotations")
                    .unwrap_or_else(|| panic!("{name}: missing annotations (all={all})"));
                for key in [
                    "title",
                    "readOnlyHint",
                    "destructiveHint",
                    "idempotentHint",
                    "openWorldHint",
                ] {
                    assert!(ann.get(key).is_some(), "{name}: missing annotations.{key}");
                }
            }
        }
    }

    #[test]
    fn more_tools_access_equals_inner_access_for_every_tool() {
        for t in crate::mcp::tools() {
            let name = t["name"].as_str().unwrap();
            if name == "more_tools" {
                continue;
            }
            for inner_args in [
                json!({"env": "e1"}),
                json!({"env": "e1", "runtimes": true}),
                json!({}),
            ] {
                let wrapped = json!({"tool": name, "args": inner_args});
                assert_eq!(
                    crate::mcp::access("more_tools", &wrapped),
                    crate::mcp::access(name, &inner_args),
                    "access mismatch for {name} with {inner_args}"
                );
            }
        }
    }

    #[test]
    fn more_tools_lists_extras_inspects_and_refuses_self_and_unknown() {
        let listed_extra = more_tools(&json!({})).unwrap();
        let arr = listed_extra["tools"].as_array().unwrap();
        assert!(!arr.is_empty());
        let core_names: Vec<&str> = CORE.iter().map(|c| c.name).collect();
        for item in arr {
            let n = item["name"].as_str().unwrap();
            assert!(!core_names.contains(&n), "core tool {n} in more_tools list");
            let s = item["summary"].as_str().unwrap();
            assert!(
                !s.is_empty() && s.chars().count() <= SUMMARY_MAX,
                "{n}: {s}"
            );
        }

        // Inspect a core tool to see its full schema (including hidden args like trace/d3d11).
        let launch_info = more_tools(&json!({"tool": "launch"})).unwrap();
        assert_eq!(launch_info["tool"], "launch");
        assert!(
            launch_info["inputSchema"]["properties"]
                .get("trace")
                .is_some()
        );

        // Refuses itself and unknown tools.
        assert!(more_tools(&json!({"tool": "more_tools"})).is_err());
        assert!(more_tools(&json!({"tool": "more_tools", "args": {}})).is_err());
        assert!(more_tools(&json!({"tool": "no_such_tool"})).is_err());
        assert!(more_tools(&json!({"args": {}})).is_err());
    }

    #[test]
    fn parse_mode_accepts_core_and_all_only() {
        assert_eq!(parse_mode("core"), Ok(false));
        assert_eq!(parse_mode("all"), Ok(true));
        assert!(parse_mode("full").is_err());
        assert!(parse_mode("").is_err());
    }
}
