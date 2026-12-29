//! `vmmate agents`: connect VMMate's MCP server to the coding agents installed on this Mac.
//!
//! This is a person's command, never an MCP tool. Where an agent ships its own CLI (`claude`,
//! `codex`, `code`, `agy`, `gemini`, `copilot`, `opencode`, `cline`), VMMate runs that CLI
//! directly with an explicit argv and no shell so each agent owns its own config format. For
//! agents whose MCP config is a plain JSON file (`cursor`, `claude-desktop`), VMMate merges
//! only `mcpServers.vmmate` safely (bounded read, no symlink traversal, backup, fsync, atomic
//! rename) and leaves every other key and server untouched.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};

/// MCP server name registered in every coding agent.
const SERVER_NAME: &str = "vmmate";
/// Subcommand passed to the VMMate binary when an agent starts the MCP server.
const MCP_ARG: &str = "mcp";
/// Maximum size of a JSON config file VMMate will read (4 MiB).
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
/// How long an agent CLI child may run before VMMate kills it.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Cap on captured stdout or stderr per child process so a chatty CLI cannot exhaust memory.
const OUTPUT_CAP: u64 = 256 * 1024;
/// Monotonic counter so atomic temp files in the same process never collide.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// CLI help printed on `-h`/`--help` and usage errors.
pub const CLI_USAGE: &str = "\
USAGE:
  vmmate agents [--json]              List known coding agents, status, and connect commands
  vmmate agents list [--json]         Same as `vmmate agents`
  vmmate agents add <agent>           Connect VMMate to an agent (idempotent)
  vmmate agents remove <agent>        Remove VMMate from an agent
  vmmate agents show <agent> [--json] Print the command or JSON to connect by hand

AGENTS:
  claude-code, codex, vscode, cursor, claude-desktop,
  antigravity, gemini, copilot, opencode, cline
  other (for `show` only: generic mcpServers JSON)";

/// Host inputs injected so tests can isolate home, PATH, `/Applications`, and the VMMate path
/// without touching the person's real machine or running any agent binary.
#[derive(Debug, Clone)]
pub struct Env {
    /// Home directory from `$HOME`, used for config paths and user bin directories.
    pub home: PathBuf,
    /// Directories split from `$PATH` (relative entries are ignored during lookup).
    pub path_dirs: Vec<PathBuf>,
    /// System bin directories searched after `$PATH` (`/opt/homebrew/bin`, `/usr/local/bin`).
    pub system_bin_dirs: Vec<PathBuf>,
    /// macOS Applications directory (`/Applications`), used for `.app` bundle detection.
    pub apps_dir: PathBuf,
    /// Absolute path to the VMMate executable to register in each agent.
    pub vmmate_cmd: PathBuf,
}

impl Env {
    /// Build the host environment from the running process (`$HOME`, `$PATH`, `current_exe`).
    pub fn host() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_default();
        let path_dirs = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let system_bin_dirs = vec![
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ];
        let apps_dir = PathBuf::from("/Applications");
        let vmmate_cmd = resolve_vmmate_command(&current_exe_abs());
        Self {
            home,
            path_dirs,
            system_bin_dirs,
            apps_dir,
            vmmate_cmd,
        }
    }
}

/// Captured result of running a coding agent's CLI command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOutput {
    /// Exit code if the child exited normally, or `None` if terminated by signal or timeout.
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

type Runner<'a> = &'a mut dyn FnMut(&Path, &[String]) -> Result<CmdOutput, String>;

/// All coding agents known to `vmmate agents` (excluding `other`, which is for `show` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Agent {
    ClaudeCode,
    Codex,
    VsCode,
    Cursor,
    ClaudeDesktop,
    Antigravity,
    Gemini,
    Copilot,
    OpenCode,
    Cline,
}

const ALL_AGENTS: [Agent; 10] = [
    Agent::ClaudeCode,
    Agent::Codex,
    Agent::VsCode,
    Agent::Cursor,
    Agent::ClaudeDesktop,
    Agent::Antigravity,
    Agent::Gemini,
    Agent::Copilot,
    Agent::OpenCode,
    Agent::Cline,
];

impl Agent {
    fn from_id(id: &str) -> Option<Self> {
        match id {
            "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "vscode" => Some(Self::VsCode),
            "cursor" => Some(Self::Cursor),
            "claude-desktop" => Some(Self::ClaudeDesktop),
            "antigravity" => Some(Self::Antigravity),
            "gemini" => Some(Self::Gemini),
            "copilot" => Some(Self::Copilot),
            "opencode" => Some(Self::OpenCode),
            "cline" => Some(Self::Cline),
            _ => None,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::VsCode => "vscode",
            Self::Cursor => "cursor",
            Self::ClaudeDesktop => "claude-desktop",
            Self::Antigravity => "antigravity",
            Self::Gemini => "gemini",
            Self::Copilot => "copilot",
            Self::OpenCode => "opencode",
            Self::Cline => "cline",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::VsCode => "VS Code",
            Self::Cursor => "Cursor",
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Antigravity => "Antigravity",
            Self::Gemini => "Gemini CLI",
            Self::Copilot => "GitHub Copilot",
            Self::OpenCode => "OpenCode",
            Self::Cline => "Cline",
        }
    }

    /// Bare CLI program name for agents configured by their own CLI.
    fn cli_program(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("claude"),
            Self::Codex => Some("codex"),
            Self::VsCode => Some("code"),
            Self::Antigravity => Some("agy"),
            Self::Gemini => Some("gemini"),
            Self::Copilot => Some("copilot"),
            Self::OpenCode => Some("opencode"),
            Self::Cline => Some("cline"),
            Self::Cursor | Self::ClaudeDesktop => None,
        }
    }

    /// Config file path for JSON-configured agents.
    fn json_config_path(self, home: &Path) -> Option<PathBuf> {
        match self {
            Self::Cursor => Some(home.join(".cursor").join("mcp.json")),
            Self::ClaudeDesktop => Some(
                home.join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json"),
            ),
            _ => None,
        }
    }

    /// Human-readable hint explaining how to check whether a CLI agent is connected,
    /// since `list` never runs agent binaries.
    fn check_hint(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("claude mcp get vmmate"),
            Self::Codex => Some("codex mcp get vmmate"),
            Self::VsCode => Some("in VS Code, open Chat: Open Customizations, MCP Servers"),
            Self::Antigravity => Some("agy mcp list"),
            Self::Gemini => Some("gemini mcp list"),
            Self::Copilot => Some("copilot mcp list"),
            Self::OpenCode => Some("opencode mcp list"),
            Self::Cline => Some("cline mcp list"),
            Self::Cursor | Self::ClaudeDesktop => None,
        }
    }

    /// Manual removal note for CLI agents that do not ship a remove subcommand.
    fn manual_remove_note(self) -> Option<&'static str> {
        match self {
            Self::VsCode => Some(
                "VS Code has no command to remove an MCP server. In VS Code, open the Command Palette, run \"Chat: Open Customizations\", open \"MCP Servers\", and remove \"vmmate\".",
            ),
            Self::OpenCode => Some(
                "OpenCode has no command to remove an MCP server. Edit your OpenCode config file and remove the \"vmmate\" entry.",
            ),
            _ => None,
        }
    }

    /// Arguments passed after the agent binary to connect VMMate (exact argv, no shell).
    fn add_args(self, cmd: &str) -> Option<Vec<String>> {
        let s = |v: &str| v.to_string();
        match self {
            Self::ClaudeCode => Some(vec![
                s("mcp"),
                s("add"),
                s("--scope"),
                s("user"),
                s(SERVER_NAME),
                s("--"),
                s(cmd),
                s(MCP_ARG),
            ]),
            Self::Codex => Some(vec![
                s("mcp"),
                s("add"),
                s(SERVER_NAME),
                s("--"),
                s(cmd),
                s(MCP_ARG),
            ]),
            Self::VsCode => Some(vec![s("--add-mcp"), vscode_mcp_json(cmd)]),
            Self::Antigravity => Some(vec![s("mcp"), s("add"), s(SERVER_NAME), s(cmd), s(MCP_ARG)]),
            Self::Gemini => Some(vec![
                s("mcp"),
                s("add"),
                s("--scope"),
                s("user"),
                s(SERVER_NAME),
                s(cmd),
                s(MCP_ARG),
            ]),
            Self::Copilot => Some(vec![
                s("mcp"),
                s("add"),
                s(SERVER_NAME),
                s("--"),
                s(cmd),
                s(MCP_ARG),
            ]),
            Self::OpenCode => Some(vec![
                s("mcp"),
                s("add"),
                s(SERVER_NAME),
                s("--global"),
                s("--"),
                s(cmd),
                s(MCP_ARG),
            ]),
            Self::Cline => Some(vec![
                s("mcp"),
                s("add"),
                s(SERVER_NAME),
                s("--yes"),
                s("--"),
                s(cmd),
                s(MCP_ARG),
            ]),
            Self::Cursor | Self::ClaudeDesktop => None,
        }
    }

    /// Arguments passed after the agent binary to remove VMMate (exact argv, no shell).
    fn remove_args(self) -> Option<Vec<String>> {
        let s = |v: &str| v.to_string();
        match self {
            Self::ClaudeCode => Some(vec![
                s("mcp"),
                s("remove"),
                s("--scope"),
                s("user"),
                s(SERVER_NAME),
            ]),
            Self::Codex => Some(vec![s("mcp"), s("remove"), s(SERVER_NAME)]),
            Self::Antigravity => Some(vec![s("mcp"), s("remove"), s(SERVER_NAME)]),
            Self::Gemini => Some(vec![
                s("mcp"),
                s("remove"),
                s("--scope"),
                s("user"),
                s(SERVER_NAME),
            ]),
            Self::Copilot => Some(vec![s("mcp"), s("remove"), s(SERVER_NAME)]),
            Self::Cline => Some(vec![s("mcp"), s("remove"), s(SERVER_NAME)]),
            Self::VsCode | Self::OpenCode | Self::Cursor | Self::ClaudeDesktop => None,
        }
    }

    /// Locate this agent on the Mac without executing it.
    fn detect(self, env: &Env) -> Option<PathBuf> {
        match self {
            Self::Cursor => {
                let app = env.apps_dir.join("Cursor.app");
                if app.is_dir() {
                    return Some(app);
                }
                if !env.home.is_absolute() {
                    return None;
                }
                let dot = env.home.join(".cursor");
                dot.is_dir().then_some(dot)
            }
            Self::ClaudeDesktop => {
                let app = env.apps_dir.join("Claude.app");
                app.is_dir().then_some(app)
            }
            Self::VsCode => find_program("code", env).or_else(|| {
                let bundled = env
                    .apps_dir
                    .join("Visual Studio Code.app")
                    .join("Contents")
                    .join("Resources")
                    .join("app")
                    .join("bin")
                    .join("code");
                is_executable_file(&bundled).then_some(bundled)
            }),
            other => other.cli_program().and_then(|prog| find_program(prog, env)),
        }
    }

    /// Line printed after a successful `add`.
    fn connected_line(self) -> String {
        if self == Self::ClaudeDesktop {
            format!(
                "Connected {} to VMMate. Restart {}, then ask it to run a Windows program.",
                self.name(),
                self.name()
            )
        } else {
            format!(
                "Connected {} to VMMate. Start a new session, then ask it to run a Windows program.",
                self.name()
            )
        }
    }
}

/// Struct with fixed field order so `--add-mcp` matches VS Code's documented JSON shape.
#[derive(Serialize)]
struct VsCodeMcp<'a> {
    name: &'a str,
    command: &'a str,
    args: [&'a str; 1],
}

/// Struct with fixed field order for Cursor's deeplink payload (`{"command","args"}`).
#[derive(Serialize)]
struct ServerEntry<'a> {
    command: &'a str,
    args: [&'a str; 1],
}

/// Compact JSON passed to `code --add-mcp`.
fn vscode_mcp_json(cmd: &str) -> String {
    serde_json::to_string(&VsCodeMcp {
        name: SERVER_NAME,
        command: cmd,
        args: [MCP_ARG],
    })
    .unwrap_or_default()
}

/// Generic `{"mcpServers":{"vmmate":{"command":"<cmd>","args":["mcp"]}}}` object.
fn generic_entry_value(cmd: &str) -> Value {
    json!({
        "mcpServers": {
            SERVER_NAME: {
                "command": cmd,
                "args": [MCP_ARG],
            }
        }
    })
}

/// Single server value stored at `mcpServers.vmmate`.
fn desired_server_value(cmd: &str) -> Value {
    json!({
        "command": cmd,
        "args": [MCP_ARG],
    })
}

/// Pretty-printed generic `mcpServers` snippet for `show` and manual-paste fallbacks.
fn generic_entry_pretty(cmd: &str) -> String {
    serde_json::to_string_pretty(&generic_entry_value(cmd)).unwrap_or_default()
}

/// Cursor one-click install link whose `config` parameter is URL-encoded base64 of
/// `{"command":"<cmd>","args":["mcp"]}`.
pub fn cursor_deeplink(cmd: &str) -> String {
    let payload = serde_json::to_string(&ServerEntry {
        command: cmd,
        args: [MCP_ARG],
    })
    .unwrap_or_default();
    let b64 = crate::util::base64(payload.as_bytes());
    let encoded = percent_encode(&b64);
    format!("cursor://anysphere.cursor-deeplink/mcp/install?name={SERVER_NAME}&config={encoded}")
}

/// RFC 3986 percent-encoding for URL query values (unreserved bytes stay literal).
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Absolute path of the current executable, falling back to `argv[0]` joined with cwd.
fn current_exe_abs() -> PathBuf {
    let p = std::env::current_exe()
        .ok()
        .or_else(|| std::env::args_os().next().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(SERVER_NAME));
    if p.is_absolute() {
        p
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(p)
    } else {
        p
    }
}

/// Resolve the VMMate binary path that coding agents should launch:
/// inside a macOS `.app` bundle, use `<bundle>.app/Contents/MacOS/vmmate`;
/// otherwise, prefer a sibling named `vmmate` when it exists; otherwise keep `exe`.
pub fn resolve_vmmate_command(exe: &Path) -> PathBuf {
    // Walk up looking for `<Name>.app/Contents/...` so a bundled `vmmate` binary registers
    // the stable `Contents/MacOS/vmmate` entry point of its app bundle.
    for ancestor in exe.ancestors().skip(1) {
        if ancestor.file_name() == Some(std::ffi::OsStr::new("Contents"))
            && let Some(bundle) = ancestor.parent()
            && bundle
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            return bundle.join("Contents").join("MacOS").join(SERVER_NAME);
        }
    }
    if let Some(dir) = exe.parent() {
        let sibling = dir.join(SERVER_NAME);
        if std::fs::metadata(&sibling).is_ok_and(|m| m.is_file()) {
            return sibling;
        }
    }
    exe.to_path_buf()
}

/// Search `PATH` (absolute entries only; relative entries are skipped so the current directory
/// is never searched) followed by standard Homebrew, `/usr/local`, and user bin directories.
fn find_program(name: &str, env: &Env) -> Option<PathBuf> {
    let user_bins: Vec<PathBuf> = if env.home.is_absolute() {
        vec![
            env.home.join(".local").join("bin"),
            env.home.join(".bun").join("bin"),
            env.home.join(".npm-global").join("bin"),
        ]
    } else {
        Vec::new()
    };
    env.path_dirs
        .iter()
        .chain(env.system_bin_dirs.iter())
        .chain(user_bins.iter())
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

/// True when `path` resolves to an existing regular file with at least one execute bit set.
/// Symlinks in the person's PATH (Homebrew, npm-global, VS Code) are trusted and followed.
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

/// `vmmate agents ...` entry point.
///
/// Exit codes: `0` done, `1` failed (with the agent's own output shown), `2` usage.
pub fn cli(args: &[String]) -> u8 {
    let env = Env::host();
    let mut runner = |prog: &Path, argv: &[String]| run_host_command(prog, argv, COMMAND_TIMEOUT);
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_cli(args, &env, &mut runner, &mut stdout, &mut stderr)
}

/// Injectable core of [`cli`], tested without touching the host or spawning real agents.
fn run_cli(
    args: &[String],
    env: &Env,
    run: Runner<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let usage = |err: &mut dyn Write, msg: &str| -> u8 {
        let _ = writeln!(err, "vmmate agents: {msg}\n{CLI_USAGE}");
        2
    };
    match args.first().map(String::as_str) {
        None => cmd_list(env, false, out),
        Some("--json") if args.len() == 1 => cmd_list(env, true, out),
        Some("-h" | "--help" | "help") if args.len() == 1 => {
            let _ = writeln!(out, "{CLI_USAGE}");
            0
        }
        Some("list") => match args.get(1..) {
            Some([]) => cmd_list(env, false, out),
            Some([flag]) if flag == "--json" => cmd_list(env, true, out),
            _ => usage(err, "usage: vmmate agents list [--json]"),
        },
        Some("add") => match args.get(1..) {
            Some([id]) => cmd_add(id, env, run, out, err),
            _ => usage(err, "usage: vmmate agents add <agent>"),
        },
        Some("remove") => match args.get(1..) {
            Some([id]) => cmd_remove(id, env, run, out, err),
            _ => usage(err, "usage: vmmate agents remove <agent>"),
        },
        Some("show") => {
            let mut json_out = false;
            let mut target: Option<&str> = None;
            for arg in args.iter().skip(1) {
                match arg.as_str() {
                    "--json" => json_out = true,
                    a if a.starts_with('-') => {
                        return usage(err, &format!("unknown option {a:?}"));
                    }
                    a if target.is_none() => target = Some(a),
                    a => return usage(err, &format!("unexpected argument {a:?}")),
                }
            }
            let Some(id) = target else {
                return usage(err, "usage: vmmate agents show <agent> [--json]");
            };
            cmd_show(id, env, json_out, out, err)
        }
        Some(other) => usage(err, &format!("unknown command {other:?}")),
    }
}

/// Connection state reported by `vmmate agents` for one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionStatus {
    Connected,
    NotConnected,
    OtherCopy(String),
    Unknown { check: &'static str },
    InvalidConfig(String),
}

/// True when `entry` is a JSON object whose `command` and `args` point to this copy of VMMate,
/// ignoring any extra fields (such as `env` or `disabled`) the person added.
fn entry_matches_command(entry: &Value, cmd: &str) -> bool {
    entry.as_object().is_some_and(|obj| {
        obj.get("command").and_then(Value::as_str) == Some(cmd)
            && obj.get("args") == Some(&json!([MCP_ARG]))
    })
}

/// Read the JSON config file (without writing) to determine whether this copy of VMMate
/// is already connected.
fn json_connection_status(home: &Path, path: &Path, cmd: &str) -> ConnectionStatus {
    let bytes = match read_config_file(home, path) {
        Ok(ReadConfig::Missing) => return ConnectionStatus::NotConnected,
        Ok(ReadConfig::Present { bytes, .. }) => bytes,
        Err(reason) => return ConnectionStatus::InvalidConfig(reason),
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return ConnectionStatus::NotConnected;
    }
    let root = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            return ConnectionStatus::InvalidConfig(format!(
                "{} does not contain a JSON object",
                path.display()
            ));
        }
        Err(e) => {
            return ConnectionStatus::InvalidConfig(format!(
                "{} is not valid JSON: {e}",
                path.display()
            ));
        }
    };
    let Some(servers_val) = root.get("mcpServers") else {
        return ConnectionStatus::NotConnected;
    };
    let Some(servers) = servers_val.as_object() else {
        return ConnectionStatus::InvalidConfig(format!(
            "mcpServers in {} is not a JSON object",
            path.display()
        ));
    };
    let Some(entry) = servers.get(SERVER_NAME) else {
        return ConnectionStatus::NotConnected;
    };
    if entry_matches_command(entry, cmd) {
        return ConnectionStatus::Connected;
    }
    let other = match entry.get("command").and_then(Value::as_str) {
        Some(path_str) if path_str != cmd => path_str.to_string(),
        Some(same) => format!("{same} (different args)"),
        None => "(unrecognized entry)".to_string(),
    };
    ConnectionStatus::OtherCopy(other)
}

fn cmd_list(env: &Env, json_out: bool, out: &mut dyn Write) -> u8 {
    let cmd = env.vmmate_cmd.to_string_lossy().into_owned();
    let mut json_agents = Vec::with_capacity(ALL_AGENTS.len());

    if !json_out {
        let _ = writeln!(out, "VMMate MCP server: {cmd} {MCP_ARG}\n");
    }

    for agent in ALL_AGENTS {
        let found_at = agent.detect(env);
        let connect_cmd = format!("vmmate agents add {}", agent.id());
        let status = match agent.json_config_path(&env.home) {
            Some(cfg) => json_connection_status(&env.home, &cfg, &cmd),
            None => ConnectionStatus::Unknown {
                check: agent.check_hint().unwrap_or("check agent MCP settings"),
            },
        };

        if json_out {
            let mut obj = Map::new();
            obj.insert("id".to_string(), json!(agent.id()));
            obj.insert("name".to_string(), json!(agent.name()));
            obj.insert("found".to_string(), json!(found_at.is_some()));
            if let Some(p) = &found_at {
                obj.insert("found_at".to_string(), json!(p.to_string_lossy()));
            }
            match &status {
                ConnectionStatus::Connected => {
                    obj.insert("connected".to_string(), json!("yes"));
                }
                ConnectionStatus::NotConnected => {
                    obj.insert("connected".to_string(), json!("no"));
                }
                ConnectionStatus::OtherCopy(other) => {
                    obj.insert("connected".to_string(), json!("other"));
                    obj.insert("connected_command".to_string(), json!(other));
                    obj.insert(
                        "connected_detail".to_string(),
                        json!(format!("connected to another copy: {other}")),
                    );
                }
                ConnectionStatus::Unknown { check } => {
                    obj.insert("connected".to_string(), json!("unknown"));
                    obj.insert("check".to_string(), json!(check));
                }
                ConnectionStatus::InvalidConfig(reason) => {
                    obj.insert("connected".to_string(), json!("invalid_config"));
                    obj.insert("error".to_string(), json!(reason));
                }
            }
            obj.insert("connect".to_string(), json!(connect_cmd));
            if let Some(cfg) = agent.json_config_path(&env.home) {
                obj.insert("config_path".to_string(), json!(cfg.to_string_lossy()));
            } else if let Some(argv) = display_add_argv(agent, env, &cmd) {
                obj.insert("command".to_string(), json!(format_argv(&argv)));
            }
            json_agents.push(Value::Object(obj));
        } else {
            let _ = writeln!(out, "{} ({})", agent.id(), agent.name());
            match &found_at {
                Some(p) => {
                    let _ = writeln!(out, "  found:     yes ({})", p.display());
                }
                None => {
                    let _ = writeln!(out, "  found:     no");
                }
            }
            match &status {
                ConnectionStatus::Connected => {
                    let _ = writeln!(out, "  connected: yes");
                }
                ConnectionStatus::NotConnected => {
                    let _ = writeln!(out, "  connected: no");
                }
                ConnectionStatus::OtherCopy(other) => {
                    let _ = writeln!(out, "  connected: connected to another copy: {other}");
                }
                ConnectionStatus::Unknown { check } => {
                    let _ = writeln!(out, "  connected: unknown (check: {check})");
                }
                ConnectionStatus::InvalidConfig(reason) => {
                    let _ = writeln!(out, "  connected: invalid config ({reason})");
                }
            }
            let _ = writeln!(out, "  connect:   {connect_cmd}\n");
        }
    }

    if json_out {
        let payload = json!({
            "server": {
                "name": SERVER_NAME,
                "command": cmd,
                "args": [MCP_ARG],
            },
            "agents": json_agents,
        });
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
    } else {
        let _ = writeln!(
            out,
            "For any other MCP client, run: vmmate agents show other"
        );
    }
    0
}

/// Build the argv displayed to a human for `show`/`list`: uses the bare program name when
/// it is in `$PATH` (or not installed), and the resolved path when found only outside `$PATH`
/// (such as VS Code's `.app` bundle).
fn display_add_argv(agent: Agent, env: &Env, cmd: &str) -> Option<Vec<String>> {
    let bare = agent.cli_program()?;
    let args = agent.add_args(cmd)?;
    let prog = display_program(agent, bare, env);
    let mut argv = Vec::with_capacity(1 + args.len());
    argv.push(prog);
    argv.extend(args);
    Some(argv)
}

fn display_remove_argv(agent: Agent, env: &Env) -> Option<Vec<String>> {
    let bare = agent.cli_program()?;
    let args = agent.remove_args()?;
    let prog = display_program(agent, bare, env);
    let mut argv = Vec::with_capacity(1 + args.len());
    argv.push(prog);
    argv.extend(args);
    Some(argv)
}

fn display_program(agent: Agent, bare: &str, env: &Env) -> String {
    let in_path = env
        .path_dirs
        .iter()
        .filter(|d| d.is_absolute())
        .map(|d| d.join(bare))
        .any(|p| is_executable_file(&p));
    if in_path {
        return bare.to_string();
    }
    match agent.detect(env) {
        Some(found) => found.to_string_lossy().into_owned(),
        None => bare.to_string(),
    }
}

fn cmd_show(id: &str, env: &Env, json_out: bool, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let cmd = env.vmmate_cmd.to_string_lossy().into_owned();
    if id == "other" {
        if json_out {
            let payload = json!({
                "id": "other",
                "name": "Other MCP client",
                "kind": "generic",
                "entry": generic_entry_value(&cmd),
            });
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_default()
            );
        } else {
            let _ = writeln!(out, "{}", generic_entry_pretty(&cmd));
        }
        return 0;
    }

    let Some(agent) = Agent::from_id(id) else {
        let _ = writeln!(err, "vmmate agents: unknown agent {id:?}\n{CLI_USAGE}");
        return 2;
    };

    if let Some(cfg) = agent.json_config_path(&env.home) {
        let deeplink = (agent == Agent::Cursor).then(|| cursor_deeplink(&cmd));
        let restart_required = agent == Agent::ClaudeDesktop;
        if json_out {
            let mut obj = Map::new();
            obj.insert("id".to_string(), json!(agent.id()));
            obj.insert("name".to_string(), json!(agent.name()));
            obj.insert("kind".to_string(), json!("json_file"));
            obj.insert("config_path".to_string(), json!(cfg.to_string_lossy()));
            obj.insert("entry".to_string(), generic_entry_value(&cmd));
            if let Some(link) = deeplink {
                obj.insert("deeplink".to_string(), json!(link));
            }
            if restart_required {
                obj.insert("restart_required".to_string(), json!(true));
            }
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default()
            );
        } else {
            let _ = writeln!(out, "Config file: {}", cfg.display());
            if restart_required {
                let _ = writeln!(out, "Restart {} after saving.", agent.name());
            }
            let _ = writeln!(out, "\n{}", generic_entry_pretty(&cmd));
            if let Some(link) = deeplink {
                let _ = writeln!(out, "\nCursor install link:\n{link}");
            }
        }
        return 0;
    }

    let Some(argv) = display_add_argv(agent, env, &cmd) else {
        let _ = writeln!(
            err,
            "vmmate agents: cannot build command for {}",
            agent.id()
        );
        return 1;
    };
    let formatted = format_argv(&argv);
    if json_out {
        let remove_argv = display_remove_argv(agent, env);
        let remove_command = remove_argv.as_deref().map(format_argv);
        let mut obj = Map::new();
        obj.insert("id".to_string(), json!(agent.id()));
        obj.insert("name".to_string(), json!(agent.name()));
        obj.insert("kind".to_string(), json!("cli"));
        obj.insert("argv".to_string(), json!(argv));
        obj.insert("command".to_string(), json!(formatted));
        if let Some(ra) = remove_argv {
            obj.insert("remove_argv".to_string(), json!(ra));
        }
        if let Some(rc) = remove_command {
            obj.insert("remove_command".to_string(), json!(rc));
        }
        if let Some(note) = agent.manual_remove_note() {
            obj.insert("remove_note".to_string(), json!(note));
        }
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default()
        );
    } else {
        let _ = writeln!(out, "{formatted}");
    }
    0
}

const AGENT_LICENCE_LINE: &str =
    "Your agent accepts the license terms of programs you ask it to install.";

fn cmd_add(id: &str, env: &Env, run: Runner<'_>, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    if id == "other" {
        let _ = writeln!(
            err,
            "vmmate agents: \"other\" cannot be configured automatically. Run `vmmate agents show other` to print the JSON entry to paste by hand."
        );
        return 2;
    }
    let Some(agent) = Agent::from_id(id) else {
        let _ = writeln!(err, "vmmate agents: unknown agent {id:?}\n{CLI_USAGE}");
        return 2;
    };
    let cmd = env.vmmate_cmd.to_string_lossy().into_owned();

    if let Some(cfg) = agent.json_config_path(&env.home) {
        return match merge_json_config(&env.home, &cfg, &cmd) {
            Ok(MergeOutcome::AlreadyConnected) => {
                let _ = writeln!(out, "{} is already connected to VMMate.", agent.name());
                let _ = writeln!(out, "{AGENT_LICENCE_LINE}");
                0
            }
            Ok(MergeOutcome::Updated) => {
                let _ = writeln!(out, "{}", agent.connected_line());
                let _ = writeln!(out, "{AGENT_LICENCE_LINE}");
                0
            }
            Err(JsonError::InvalidJson { message }) => {
                let _ = writeln!(
                    err,
                    "vmmate agents: {message}\nNothing was changed. Add this entry to {} by hand:\n\n{}",
                    cfg.display(),
                    generic_entry_pretty(&cmd)
                );
                1
            }
            Err(JsonError::Refused(message)) => {
                let _ = writeln!(err, "vmmate agents: {message}");
                1
            }
        };
    }

    let Some(prog) = agent.detect(env) else {
        let _ = writeln!(
            err,
            "vmmate agents: {} was not found on this Mac. Install it first, or run `vmmate agents show {}` to see the command.",
            agent.name(),
            agent.id()
        );
        return 1;
    };
    let Some(add_args) = agent.add_args(&cmd) else {
        let _ = writeln!(err, "vmmate agents: no add command for {}", agent.id());
        return 1;
    };

    match run(&prog, &add_args) {
        Ok(res) if !res.timed_out && res.status == Some(0) => {
            let _ = writeln!(out, "{}", agent.connected_line());
            let _ = writeln!(out, "{AGENT_LICENCE_LINE}");
            0
        }
        Ok(res)
            if !res.timed_out && looks_already_exists(&res) && agent.remove_args().is_some() =>
        {
            // Some agent CLIs (such as `claude mcp add`) fail when the server name already
            // exists. Remove and re-add once so `vmmate agents add` stays idempotent and
            // updates the command path when VMMate moved.
            let Some(rem_args) = agent.remove_args() else {
                report_cmd_failure(agent.name(), &res, err);
                return 1;
            };
            match run(&prog, &rem_args) {
                Ok(rem) if !rem.timed_out && rem.status == Some(0) => {}
                Ok(rem) => {
                    report_cmd_failure(agent.name(), &rem, err);
                    return 1;
                }
                Err(e) => {
                    let _ = writeln!(err, "vmmate agents: {e}");
                    return 1;
                }
            }
            match run(&prog, &add_args) {
                Ok(retry) if !retry.timed_out && retry.status == Some(0) => {
                    let _ = writeln!(out, "{}", agent.connected_line());
                    let _ = writeln!(out, "{AGENT_LICENCE_LINE}");
                    0
                }
                Ok(retry) => {
                    report_cmd_failure(agent.name(), &retry, err);
                    report_removed_add_manual(agent, env, &cmd, err);
                    1
                }
                Err(e) => {
                    let _ = writeln!(err, "vmmate agents: {e}");
                    report_removed_add_manual(agent, env, &cmd, err);
                    1
                }
            }
        }
        Ok(res) => {
            report_cmd_failure(agent.name(), &res, err);
            1
        }
        Err(e) => {
            let _ = writeln!(err, "vmmate agents: {e}");
            1
        }
    }
}

fn cmd_remove(
    id: &str,
    env: &Env,
    run: Runner<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if id == "other" {
        let _ = writeln!(
            err,
            "vmmate agents: \"other\" cannot be removed automatically. Remove the \"vmmate\" entry from your agent's MCP config file."
        );
        return 2;
    }
    let Some(agent) = Agent::from_id(id) else {
        let _ = writeln!(err, "vmmate agents: unknown agent {id:?}\n{CLI_USAGE}");
        return 2;
    };

    if let Some(cfg) = agent.json_config_path(&env.home) {
        return match remove_json_config(&env.home, &cfg) {
            Ok(RemoveOutcome::NotPresent) => {
                let _ = writeln!(out, "{} is not connected to VMMate.", agent.name());
                0
            }
            Ok(RemoveOutcome::Removed) => {
                if agent == Agent::ClaudeDesktop {
                    let _ = writeln!(
                        out,
                        "Removed VMMate from {}. Restart {} for the change to take effect.",
                        agent.name(),
                        agent.name()
                    );
                } else {
                    let _ = writeln!(out, "Removed VMMate from {}.", agent.name());
                }
                0
            }
            Err(JsonError::InvalidJson { message }) | Err(JsonError::Refused(message)) => {
                let _ = writeln!(err, "vmmate agents: {message}");
                1
            }
        };
    }

    if let Some(note) = agent.manual_remove_note() {
        let _ = writeln!(err, "vmmate agents: {note}");
        return 1;
    }

    let Some(prog) = agent.detect(env) else {
        let _ = writeln!(
            err,
            "vmmate agents: {} was not found on this Mac.",
            agent.name()
        );
        return 1;
    };
    let Some(rem_args) = agent.remove_args() else {
        let _ = writeln!(err, "vmmate agents: no remove command for {}", agent.id());
        return 1;
    };

    match run(&prog, &rem_args) {
        Ok(res) if !res.timed_out && res.status == Some(0) => {
            let _ = writeln!(out, "Removed VMMate from {}.", agent.name());
            0
        }
        Ok(res) => {
            report_cmd_failure(agent.name(), &res, err);
            1
        }
        Err(e) => {
            let _ = writeln!(err, "vmmate agents: {e}");
            1
        }
    }
}

fn looks_already_exists(out: &CmdOutput) -> bool {
    let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
    combined.contains("already exists") || combined.contains("already configured")
}

fn report_cmd_failure(agent_name: &str, out: &CmdOutput, err: &mut dyn Write) {
    if out.timed_out {
        let _ = writeln!(
            err,
            "vmmate agents: {agent_name} timed out after {} seconds and was stopped.",
            COMMAND_TIMEOUT.as_secs()
        );
    } else if let Some(code) = out.status {
        let _ = writeln!(
            err,
            "vmmate agents: {agent_name} failed (exit code {code})."
        );
    } else {
        let _ = writeln!(err, "vmmate agents: {agent_name} terminated by signal.");
    }
    let stdout = out.stdout.trim();
    let stderr = out.stderr.trim();
    if !stdout.is_empty() {
        let _ = writeln!(err, "{stdout}");
    }
    if !stderr.is_empty() {
        let _ = writeln!(err, "{stderr}");
    }
}

/// Explain that removing the existing entry succeeded before the second `add` failed, and print
/// the exact command to reconnect by hand.
fn report_removed_add_manual(agent: Agent, env: &Env, cmd: &str, err: &mut dyn Write) {
    let manual = display_add_argv(agent, env, cmd)
        .as_deref()
        .map(format_argv)
        .unwrap_or_else(|| format!("vmmate agents add {}", agent.id()));
    let _ = writeln!(
        err,
        "The old \"vmmate\" entry in {} was removed, so VMMate is not connected right now. \
         Run this command by hand to add it back:\n  {manual}",
        agent.name()
    );
}

/// Format an argv list as a readable POSIX shell command for human copy-paste (`show` only;
/// VMMate itself never invokes a shell).
fn format_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b':' | b'@')
        })
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

// ---- JSON config file merge & remove ----

/// Identity snapshot of a config file at read time so VMMate refuses to overwrite a file
/// changed concurrently by the agent app or another process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileStamp {
    Missing,
    Present {
        dev: u64,
        ino: u64,
        mtime: i64,
        mtime_nsec: i64,
        len: u64,
    },
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self::Present {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            len: meta.len(),
        }
    }

    fn current(path: &Path) -> Result<Self, String> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(format!(
                        "refusing to replace {}: not a regular file",
                        path.display()
                    ));
                }
                Ok(Self::from_meta(&meta))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::Missing),
            Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
        }
    }
}

enum ReadConfig {
    Missing,
    Present {
        bytes: Vec<u8>,
        mode: u32,
        stamp: FileStamp,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeOutcome {
    AlreadyConnected,
    Updated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveOutcome {
    NotPresent,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsonError {
    InvalidJson { message: String },
    Refused(String),
}

/// Verify no existing path component strictly below `home` is a symlink, so config reads and
/// writes never escape into an unexpected directory while still allowing `home` itself to live
/// under macOS `/var -> /private/var` in tests.
fn check_no_symlink_under(home: &Path, path: &Path) -> Result<(), String> {
    let Ok(rel) = path.strip_prefix(home) else {
        return Ok(());
    };
    let mut cur = home.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("refusing to follow symlink at {}", cur.display()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("cannot inspect {}: {e}", cur.display())),
        }
    }
    Ok(())
}

/// Read at most [`MAX_CONFIG_BYTES`] from a regular file without following a symlink or
/// blocking on a FIFO.
fn read_config_file(home: &Path, path: &Path) -> Result<ReadConfig, String> {
    if !home.is_absolute() || !path.is_absolute() {
        return Err("HOME is not set to an absolute path".to_string());
    }
    check_no_symlink_under(home, path)?;
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ReadConfig::Missing),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(format!(
                "refusing to use symlinked config file {}",
                path.display()
            ));
        }
        Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "refusing to use {}: not a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "refusing to read {}: file is larger than 4 MiB ({} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    let stamp = FileStamp::from_meta(&meta);
    let mut bytes = Vec::new();
    let mut limited = f.take(MAX_CONFIG_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!(
            "refusing to read {}: file grew past 4 MiB while reading",
            path.display()
        ));
    }
    Ok(ReadConfig::Present { bytes, mode, stamp })
}

fn backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".vmmate-backup");
    PathBuf::from(os)
}

/// Write `bytes` to a brand-new temp file in the same directory as `path`, apply `mode`,
/// fsync the file, re-check `expected` right before the rename so concurrent edits are never
/// clobbered, and atomically rename it into place.
fn write_atomic(path: &Path, bytes: &[u8], mode: u32, expected: &FileStamp) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent folder", path.display()))?;
    let pid = std::process::id();
    let (tmp_path, mut file) = loop {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".vmmate-tmp-{pid}-{n}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create temp file in {}: {e}",
                    parent.display()
                ));
            }
        }
    };
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("cannot write {}: {e}", tmp_path.display()));
    }
    let now = match FileStamp::current(path) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
    };
    if &now != expected {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("the file changed meanwhile: run the command again".to_string());
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("cannot replace {}: {e}", path.display()));
    }
    // Best-effort directory fsync so the directory entry survives power loss.
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Back up an existing config file to `<file>.vmmate-backup` once, keeping the first backup
/// intact on later edits and refusing if the backup path is a symlink or directory.
fn write_backup(path: &Path, old_bytes: &[u8], old_mode: u32) -> Result<(), String> {
    let bak = backup_path(path);
    match std::fs::symlink_metadata(&bak) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to use symlinked backup {}",
                    bak.display()
                ));
            }
            if meta.is_dir() {
                return Err(format!(
                    "refusing to use directory at backup path {}",
                    bak.display()
                ));
            }
            // Keep the first backup so later updates never overwrite the person's original file.
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot inspect backup {}: {e}", bak.display())),
    }
    write_atomic(&bak, old_bytes, old_mode, &FileStamp::Missing)
}

fn parse_root_object(path: &Path, bytes: &[u8]) -> Result<Map<String, Value>, JsonError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(JsonError::InvalidJson {
            message: format!(
                "{} must contain a JSON object at the top level.",
                path.display()
            ),
        }),
        Err(e) => Err(JsonError::InvalidJson {
            message: format!(
                "{} is not valid JSON (comments are not supported): {e}",
                path.display()
            ),
        }),
    }
}

/// Merge `mcpServers.vmmate` into `path`, preserving every other key, server entry, and any
/// extra fields the person added to an existing `mcpServers.vmmate` object.
fn merge_json_config(home: &Path, path: &Path, cmd: &str) -> Result<MergeOutcome, JsonError> {
    let existing = read_config_file(home, path).map_err(JsonError::Refused)?;
    let (mut root, old_file, stamp) = match existing {
        ReadConfig::Missing => (Map::new(), None, FileStamp::Missing),
        ReadConfig::Present { bytes, mode, stamp } => {
            let map = parse_root_object(path, &bytes)?;
            (map, Some((bytes, mode)), stamp)
        }
    };

    let servers_entry = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(servers) = servers_entry.as_object_mut() else {
        return Err(JsonError::InvalidJson {
            message: format!("mcpServers in {} is not a JSON object.", path.display()),
        });
    };

    if let Some(existing_entry) = servers.get(SERVER_NAME)
        && entry_matches_command(existing_entry, cmd)
    {
        return Ok(MergeOutcome::AlreadyConnected);
    }
    if let Some(Value::Object(obj)) = servers.get_mut(SERVER_NAME) {
        obj.insert("command".to_string(), json!(cmd));
        obj.insert("args".to_string(), json!([MCP_ARG]));
    } else {
        servers.insert(SERVER_NAME.to_string(), desired_server_value(cmd));
    }

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| JsonError::Refused(format!("cannot format JSON: {e}")))?;
    rendered.push('\n');

    if let Some((old_bytes, old_mode)) = old_file {
        check_no_symlink_under(home, path).map_err(JsonError::Refused)?;
        if FileStamp::current(path).map_err(JsonError::Refused)? != stamp {
            return Err(JsonError::Refused(
                "the file changed meanwhile: run the command again".to_string(),
            ));
        }
        write_backup(path, &old_bytes, old_mode).map_err(JsonError::Refused)?;
        write_atomic(path, rendered.as_bytes(), old_mode, &stamp).map_err(JsonError::Refused)?;
    } else {
        check_no_symlink_under(home, path).map_err(JsonError::Refused)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                JsonError::Refused(format!("cannot create {}: {e}", parent.display()))
            })?;
        }
        write_atomic(path, rendered.as_bytes(), 0o600, &stamp).map_err(JsonError::Refused)?;
    }
    Ok(MergeOutcome::Updated)
}

/// Remove `mcpServers.vmmate` from `path`, keeping every other server and top-level key.
fn remove_json_config(home: &Path, path: &Path) -> Result<RemoveOutcome, JsonError> {
    let existing = read_config_file(home, path).map_err(JsonError::Refused)?;
    let (old_bytes, old_mode, stamp) = match existing {
        ReadConfig::Missing => return Ok(RemoveOutcome::NotPresent),
        ReadConfig::Present { bytes, mode, stamp } => (bytes, mode, stamp),
    };
    if old_bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(RemoveOutcome::NotPresent);
    }

    let mut root = parse_root_object(path, &old_bytes)?;
    let Some(servers_val) = root.get_mut("mcpServers") else {
        return Ok(RemoveOutcome::NotPresent);
    };
    let Some(servers) = servers_val.as_object_mut() else {
        return Err(JsonError::InvalidJson {
            message: format!("mcpServers in {} is not a JSON object.", path.display()),
        });
    };
    if servers.remove(SERVER_NAME).is_none() {
        return Ok(RemoveOutcome::NotPresent);
    }

    let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| JsonError::Refused(format!("cannot format JSON: {e}")))?;
    rendered.push('\n');

    check_no_symlink_under(home, path).map_err(JsonError::Refused)?;
    if FileStamp::current(path).map_err(JsonError::Refused)? != stamp {
        return Err(JsonError::Refused(
            "the file changed meanwhile: run the command again".to_string(),
        ));
    }
    write_backup(path, &old_bytes, old_mode).map_err(JsonError::Refused)?;
    write_atomic(path, rendered.as_bytes(), old_mode, &stamp).map_err(JsonError::Refused)?;
    Ok(RemoveOutcome::Removed)
}

// ---- Host command execution ----

/// Drain a child output pipe on its own thread, keeping at most [`OUTPUT_CAP`] bytes so a
/// chatty child never blocks on a full pipe or exhausts memory.
fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.by_ref().take(OUTPUT_CAP).read_to_end(&mut buf);
            let _ = std::io::copy(&mut p, &mut std::io::sink());
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Kill the child's own process group (started via `process_group(0)`) so wrapper scripts
/// do not leave grandchildren alive or holding pipes open after a timeout.
fn kill_process_group(pid: u32) {
    if let Ok(pgid) = libc::pid_t::try_from(pid)
        && pgid > 0
    {
        // SAFETY: negative pid targets only the dedicated process group `pgid` of this child.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

/// Execute an agent's own CLI directly (no shell, explicit argv), inheriting the person's
/// environment (`HOME`, `CODEX_HOME`, etc.) untouched, and killing the process group after
/// `timeout`.
#[allow(
    clippy::disallowed_methods,
    reason = "runs the user's coding agent CLI on the host (never a Windows engine or guest binary) with direct argv and no shell"
)]
fn run_host_command(prog: &Path, args: &[String], timeout: Duration) -> Result<CmdOutput, String> {
    let mut cmd = std::process::Command::new(prog);
    crate::policy::clean_signal_mask(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", prog.display()))?;
    let pid = child.id();
    let out_thread = spawn_reader(child.stdout.take());
    let err_thread = spawn_reader(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_process_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("wait failed for {}: {e}", prog.display()));
            }
        }
    };

    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(CmdOutput {
        status: status.and_then(|s| s.code()),
        stdout,
        stderr,
        timed_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempSandbox {
        root: PathBuf,
        home: PathBuf,
        bin: PathBuf,
        apps: PathBuf,
    }

    impl TempSandbox {
        fn new(tag: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("vmmate-agents-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let home = root.join("home");
            let bin = root.join("bin");
            let apps = root.join("Applications");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(&apps).unwrap();
            Self {
                root,
                home,
                bin,
                apps,
            }
        }

        fn make_exe(&self, dir: &Path, name: &str) -> PathBuf {
            std::fs::create_dir_all(dir).unwrap();
            let p = dir.join(name);
            std::fs::write(&p, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        fn env(&self, vmmate_cmd: PathBuf) -> Env {
            Env {
                home: self.home.clone(),
                path_dirs: vec![self.bin.clone()],
                system_bin_dirs: Vec::new(),
                apps_dir: self.apps.clone(),
                vmmate_cmd,
            }
        }
    }

    impl Drop for TempSandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn ok_output() -> CmdOutput {
        CmdOutput {
            status: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
        }
    }

    fn s_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn percent_decode(s: &str) -> Vec<u8> {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        out
    }

    fn base64_decode(data: &[u8]) -> Vec<u8> {
        let val = |b: u8| -> u32 {
            match b {
                b'A'..=b'Z' => (b - b'A') as u32,
                b'a'..=b'z' => (b - b'a' + 26) as u32,
                b'0'..=b'9' => (b - b'0' + 52) as u32,
                b'+' => 62,
                b'/' => 63,
                _ => panic!("unexpected base64 byte {b}"),
            }
        };
        assert_eq!(data.len() % 4, 0);
        let mut out = Vec::with_capacity(data.len() / 4 * 3);
        for chunk in data.chunks(4) {
            let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
            let a = val(chunk[0]);
            let b = val(chunk[1]);
            let c = if chunk[2] == b'=' { 0 } else { val(chunk[2]) };
            let d = if chunk[3] == b'=' { 0 } else { val(chunk[3]) };
            let n = (a << 18) | (b << 12) | (c << 6) | d;
            out.push((n >> 16) as u8);
            if pad < 2 {
                out.push((n >> 8) as u8);
            }
            if pad < 1 {
                out.push(n as u8);
            }
        }
        out
    }

    #[test]
    fn exact_argv_for_every_cli_agent_including_path_with_space() {
        let sb = TempSandbox::new("argv");
        let cmd_path = PathBuf::from("/Applications/My VMMate.app/Contents/MacOS/vmmate");
        let cmd_str = cmd_path.to_str().unwrap();

        type Case<'a> = (&'a str, &'a str, Vec<&'a str>, Option<Vec<&'a str>>);
        let cli_agents: &[Case] = &[
            (
                "claude-code",
                "claude",
                vec![
                    "mcp", "add", "--scope", "user", "vmmate", "--", cmd_str, "mcp",
                ],
                Some(vec!["mcp", "remove", "--scope", "user", "vmmate"]),
            ),
            (
                "codex",
                "codex",
                vec!["mcp", "add", "vmmate", "--", cmd_str, "mcp"],
                Some(vec!["mcp", "remove", "vmmate"]),
            ),
            (
                "vscode",
                "code",
                vec![
                    "--add-mcp",
                    r#"{"name":"vmmate","command":"/Applications/My VMMate.app/Contents/MacOS/vmmate","args":["mcp"]}"#,
                ],
                None,
            ),
            (
                "antigravity",
                "agy",
                vec!["mcp", "add", "vmmate", cmd_str, "mcp"],
                Some(vec!["mcp", "remove", "vmmate"]),
            ),
            (
                "gemini",
                "gemini",
                vec!["mcp", "add", "--scope", "user", "vmmate", cmd_str, "mcp"],
                Some(vec!["mcp", "remove", "--scope", "user", "vmmate"]),
            ),
            (
                "copilot",
                "copilot",
                vec!["mcp", "add", "vmmate", "--", cmd_str, "mcp"],
                Some(vec!["mcp", "remove", "vmmate"]),
            ),
            (
                "opencode",
                "opencode",
                vec!["mcp", "add", "vmmate", "--global", "--", cmd_str, "mcp"],
                None,
            ),
            (
                "cline",
                "cline",
                vec!["mcp", "add", "vmmate", "--yes", "--", cmd_str, "mcp"],
                Some(vec!["mcp", "remove", "vmmate"]),
            ),
        ];

        for (id, prog, want_add, want_remove) in cli_agents {
            let exe = sb.make_exe(&sb.bin, prog);
            let env = sb.env(cmd_path.clone());

            let seen = std::cell::RefCell::new(Vec::<(PathBuf, Vec<String>)>::new());
            let mut runner = |p: &Path, a: &[String]| {
                seen.borrow_mut().push((p.to_path_buf(), a.to_vec()));
                Ok(ok_output())
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = run_cli(&s_args(&["add", id]), &env, &mut runner, &mut out, &mut err);
            assert_eq!(rc, 0, "add {id} failed: {}", String::from_utf8_lossy(&err));
            assert_eq!(seen.borrow().len(), 1, "expected 1 call for add {id}");
            assert_eq!(seen.borrow()[0].0, exe);
            assert_eq!(
                seen.borrow()[0].1,
                s_args(want_add),
                "wrong add argv for {id}"
            );
            let out_s = String::from_utf8(out).unwrap();
            assert!(
                out_s.contains("to VMMate."),
                "unexpected add output: {out_s}"
            );
            assert!(!out_s.contains('\u{2014}'), "em dash found in {out_s}");

            seen.borrow_mut().clear();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = run_cli(
                &s_args(&["remove", id]),
                &env,
                &mut runner,
                &mut out,
                &mut err,
            );
            if let Some(rem) = want_remove {
                assert_eq!(
                    rc,
                    0,
                    "remove {id} failed: {}",
                    String::from_utf8_lossy(&err)
                );
                assert_eq!(seen.borrow().len(), 1);
                assert_eq!(seen.borrow()[0].0, exe);
                assert_eq!(
                    seen.borrow()[0].1,
                    s_args(rem),
                    "wrong remove argv for {id}"
                );
            } else {
                assert_eq!(rc, 1, "expected manual removal exit 1 for {id}");
                assert!(seen.borrow().is_empty());
                let err_s = String::from_utf8(err).unwrap();
                if *id == "vscode" {
                    assert!(err_s.contains("Chat: Open Customizations"));
                    assert!(err_s.contains("MCP Servers"));
                } else if *id == "opencode" {
                    assert!(err_s.to_ascii_lowercase().contains("config"));
                }
            }
        }
    }

    #[test]
    fn claude_code_add_output_line_matches_copy() {
        let sb = TempSandbox::new("claude-line");
        sb.make_exe(&sb.bin, "claude");
        let env = sb.env(PathBuf::from(
            "/Applications/VMMate.app/Contents/MacOS/vmmate",
        ));
        let mut runner = |_: &Path, _: &[String]| Ok(ok_output());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "claude-code"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Connected Claude Code to VMMate. Start a new session, then ask it to run a Windows program.\nYour agent accepts the license terms of programs you ask it to install.\n"
        );
    }

    #[test]
    fn cli_add_retries_on_already_exists_for_idempotency() {
        let sb = TempSandbox::new("idempotent-cli");
        sb.make_exe(&sb.bin, "claude");
        let env = sb.env(PathBuf::from(
            "/Applications/VMMate.app/Contents/MacOS/vmmate",
        ));
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut runner = |_: &Path, a: &[String]| {
            calls.push(a.to_vec());
            if calls.len() == 1 {
                Ok(CmdOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "Error: MCP server vmmate already exists".to_string(),
                    timed_out: false,
                })
            } else {
                Ok(ok_output())
            }
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "claude-code"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0][1], "add");
        assert_eq!(calls[1][1], "remove");
        assert_eq!(calls[2][1], "add");
    }

    #[test]
    fn cli_failure_shows_agent_output_and_exits_1() {
        let sb = TempSandbox::new("cli-fail");
        sb.make_exe(&sb.bin, "codex");
        let env = sb.env(PathBuf::from("/usr/local/bin/vmmate"));
        let mut runner = |_: &Path, _: &[String]| {
            Ok(CmdOutput {
                status: Some(1),
                stdout: String::new(),
                stderr: "codex: config is locked".to_string(),
                timed_out: false,
            })
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "codex"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        let err_s = String::from_utf8(err).unwrap();
        assert!(err_s.contains("codex: config is locked"), "{err_s}");
    }

    #[test]
    fn resolve_vmmate_command_handles_bundle_and_sibling() {
        let bundle_vmmate = Path::new("/Applications/VMMate.app/Contents/MacOS/vmmate");
        assert_eq!(
            resolve_vmmate_command(bundle_vmmate),
            PathBuf::from("/Applications/VMMate.app/Contents/MacOS/vmmate")
        );

        let sb = TempSandbox::new("resolve-cmd");
        let vmmate = sb.make_exe(&sb.bin, "vmmate");
        assert_eq!(resolve_vmmate_command(&vmmate), vmmate);

        let vmmate = sb.make_exe(&sb.bin, "vmmate");
        assert_eq!(resolve_vmmate_command(&vmmate), vmmate);
    }

    #[test]
    fn find_program_skips_relative_path_and_checks_extra_dirs_and_vscode_app() {
        let sb = TempSandbox::new("lookup");
        // A relative PATH entry must never be searched.
        let mut env = sb.env(PathBuf::from("/usr/local/bin/vmmate"));
        env.path_dirs = vec![PathBuf::from("."), PathBuf::from("relative/bin")];
        assert!(find_program("claude", &env).is_none());

        // User bin dir (~/.local/bin) is searched automatically.
        let local_claude = sb.make_exe(&sb.home.join(".local/bin"), "claude");
        assert_eq!(find_program("claude", &env), Some(local_claude));

        // VS Code fallback inside /Applications/Visual Studio Code.app works when `code` is not in PATH.
        let vscode_bin = sb.make_exe(
            &sb.apps
                .join("Visual Studio Code.app/Contents/Resources/app/bin"),
            "code",
        );
        assert_eq!(Agent::VsCode.detect(&env), Some(vscode_bin));
    }

    #[test]
    fn json_merge_into_missing_and_empty_file() {
        let sb = TempSandbox::new("json-empty");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));
        let cursor_cfg = sb.home.join(".cursor/mcp.json");

        // Missing file -> creates file with mode 0600, no backup.
        let mut runner = |_: &Path, _: &[String]| panic!("must not run CLI for cursor");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(cursor_cfg.is_file());
        assert!(!backup_path(&cursor_cfg).exists());
        let mode = std::fs::metadata(&cursor_cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let parsed: Value = serde_json::from_slice(&std::fs::read(&cursor_cfg).unwrap()).unwrap();
        assert_eq!(
            parsed,
            json!({"mcpServers": {"vmmate": {"command": cmd, "args": ["mcp"]}}})
        );

        // Empty existing file -> creates backup and preserves its mode.
        let claude_cfg = sb
            .home
            .join("Library/Application Support/Claude/claude_desktop_config.json");
        std::fs::create_dir_all(claude_cfg.parent().unwrap()).unwrap();
        std::fs::write(&claude_cfg, b"   \n").unwrap();
        std::fs::set_permissions(&claude_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "claude-desktop"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("Restart Claude Desktop")
        );
        assert_eq!(std::fs::read(backup_path(&claude_cfg)).unwrap(), b"   \n");
        let mode = std::fs::metadata(&claude_cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn json_merge_existing_keeps_other_servers_and_keys_and_makes_backup() {
        let sb = TempSandbox::new("json-existing");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));
        let cfg = sb.home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let original = r#"{
  "theme": "dark",
  "mcpServers": {
    "other": {
      "command": "/usr/local/bin/other",
      "args": ["--serve"],
      "env": {"FOO": "bar"}
    }
  }
}
"#;
        std::fs::write(&cfg, original).unwrap();
        std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o640)).unwrap();

        let mut runner = |_: &Path, _: &[String]| panic!("must not run CLI");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));

        // Backup matches original bytes and mode.
        let bak = backup_path(&cfg);
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), original);
        assert_eq!(
            std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let parsed: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(
            parsed["mcpServers"]["other"]["command"],
            "/usr/local/bin/other"
        );
        assert_eq!(parsed["mcpServers"]["other"]["env"]["FOO"], "bar");
        assert_eq!(parsed["mcpServers"]["vmmate"]["command"], cmd);
        assert_eq!(parsed["mcpServers"]["vmmate"]["args"], json!(["mcp"]));

        // Running add again reports "already connected" and does not write or touch backup.
        std::fs::remove_file(&bak).unwrap();
        let before = std::fs::read(&cfg).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0);
        let out_s = String::from_utf8(out).unwrap();
        assert!(out_s.contains("already connected"), "{out_s}");
        assert!(
            !bak.exists(),
            "must not create backup when already connected"
        );
        assert_eq!(std::fs::read(&cfg).unwrap(), before);
    }

    #[test]
    fn json_invalid_and_comments_are_refused_untouched() {
        let sb = TempSandbox::new("json-invalid");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));
        let cfg = sb.home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();

        for bad in [
            "// comment\n{\"mcpServers\": {}}\n",
            "{ invalid json",
            "[\"not\", \"an\", \"object\"]",
        ] {
            std::fs::write(&cfg, bad).unwrap();
            let mut runner = |_: &Path, _: &[String]| panic!("must not run CLI");
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = run_cli(
                &s_args(&["add", "cursor"]),
                &env,
                &mut runner,
                &mut out,
                &mut err,
            );
            assert_eq!(rc, 1);
            assert_eq!(std::fs::read_to_string(&cfg).unwrap(), bad);
            assert!(!backup_path(&cfg).exists());
            let err_s = String::from_utf8(err).unwrap();
            assert!(
                err_s.contains("\"vmmate\""),
                "must print entry to paste: {err_s}"
            );
            assert!(err_s.contains(cmd), "must print command to paste: {err_s}");
        }
    }

    #[test]
    fn json_symlinked_config_and_parent_are_refused() {
        let sb = TempSandbox::new("json-symlink");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));

        // Direct symlink for mcp.json
        let target = sb.root.join("outside.json");
        std::fs::write(&target, b"{}\n").unwrap();
        let cursor_dir = sb.home.join(".cursor");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        let cfg = cursor_dir.join("mcp.json");
        std::os::unix::fs::symlink(&target, &cfg).unwrap();

        let mut runner = |_: &Path, _: &[String]| panic!("must not run CLI");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}\n");
        let err_s = String::from_utf8(err).unwrap();
        assert!(err_s.to_ascii_lowercase().contains("symlink"), "{err_s}");

        // Broken symlink must also be refused, never overwritten.
        std::fs::remove_file(&cfg).unwrap();
        std::os::unix::fs::symlink(sb.root.join("does-not-exist.json"), &cfg).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        assert!(
            std::fs::symlink_metadata(&cfg)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Symlinked parent directory (~/.cursor -> outside_dir) must also be refused.
        std::fs::remove_dir_all(&cursor_dir).unwrap();
        let outside_dir = sb.root.join("outside-cursor");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::os::unix::fs::symlink(&outside_dir, &cursor_dir).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        assert!(!outside_dir.join("mcp.json").exists());
    }

    #[test]
    fn json_oversized_file_is_refused_and_other_copy_is_updated_with_backup() {
        let sb = TempSandbox::new("json-size-and-update");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));
        let cfg = sb.home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();

        // Sparse file over 4 MiB is refused before reading.
        std::fs::File::create(&cfg)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        let mut runner = |_: &Path, _: &[String]| panic!("must not run CLI");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        assert!(String::from_utf8(err).unwrap().contains("4 MiB"));

        // Existing entry pointing to an older copy is replaced and backed up.
        let old = json!({
            "mcpServers": {
                "other": {"command": "/bin/other", "args": []},
                "vmmate": {"command": "/old/vmmate", "args": ["mcp"]}
            }
        });
        let old_text = serde_json::to_string_pretty(&old).unwrap();
        std::fs::write(&cfg, &old_text).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(
            std::fs::read_to_string(backup_path(&cfg)).unwrap(),
            old_text
        );
        let parsed: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(parsed["mcpServers"]["vmmate"]["command"], cmd);
        assert_eq!(parsed["mcpServers"]["other"]["command"], "/bin/other");
    }

    #[test]
    fn cli_timeout_reports_failure_and_exits_1() {
        let sb = TempSandbox::new("cli-timeout");
        sb.make_exe(&sb.bin, "gemini");
        let env = sb.env(PathBuf::from("/usr/local/bin/vmmate"));
        let mut runner = |_: &Path, _: &[String]| {
            Ok(CmdOutput {
                status: None,
                stdout: String::new(),
                stderr: "waiting for prompt".to_string(),
                timed_out: true,
            })
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "gemini"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        let err_s = String::from_utf8(err).unwrap();
        assert!(err_s.contains("timed out"), "{err_s}");
        assert!(err_s.contains("waiting for prompt"), "{err_s}");
    }

    #[test]
    fn json_remove_keeps_other_servers_and_keys() {
        let sb = TempSandbox::new("json-remove");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));
        let cfg = sb.home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let initial = json!({
            "keepMe": true,
            "mcpServers": {
                "other": {"command": "/bin/other", "args": ["run"]},
                "vmmate": {"command": cmd, "args": ["mcp"]}
            }
        });
        std::fs::write(&cfg, serde_json::to_string_pretty(&initial).unwrap()).unwrap();

        let mut runner = |_: &Path, _: &[String]| panic!("must not run CLI");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["remove", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert!(backup_path(&cfg).is_file());

        let after: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(after["keepMe"], true);
        assert_eq!(after["mcpServers"]["other"]["command"], "/bin/other");
        assert!(after["mcpServers"].get("vmmate").is_none());

        // Second remove is a clean no-op.
        std::fs::remove_file(backup_path(&cfg)).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["remove", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0);
        assert!(!backup_path(&cfg).exists());
    }

    #[test]
    fn cursor_deeplink_decodes_back_to_entry() {
        let cmd = "/Applications/My VMMate.app/Contents/MacOS/vmmate";
        let link = cursor_deeplink(cmd);
        let prefix = "cursor://anysphere.cursor-deeplink/mcp/install?name=vmmate&config=";
        let encoded = link
            .strip_prefix(prefix)
            .expect("missing cursor deeplink prefix");
        let b64 = percent_decode(encoded);
        let raw_json = base64_decode(&b64);
        let parsed: Value = serde_json::from_slice(&raw_json).unwrap();
        assert_eq!(parsed, json!({"command": cmd, "args": ["mcp"]}));
    }

    #[test]
    fn list_reports_found_connected_other_copy_and_never_runs_clis() {
        let sb = TempSandbox::new("list");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        sb.make_exe(&sb.bin, "claude");
        std::fs::create_dir_all(sb.apps.join("Cursor.app")).unwrap();
        std::fs::create_dir_all(sb.apps.join("Claude.app")).unwrap();

        // Cursor connected to this copy.
        let cursor_cfg = sb.home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cursor_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &cursor_cfg,
            serde_json::to_string(&generic_entry_value(cmd)).unwrap(),
        )
        .unwrap();

        // Claude Desktop connected to a different copy.
        let claude_cfg = sb
            .home
            .join("Library/Application Support/Claude/claude_desktop_config.json");
        std::fs::create_dir_all(claude_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &claude_cfg,
            serde_json::to_string(&generic_entry_value("/old/path/vmmate")).unwrap(),
        )
        .unwrap();

        let env = sb.env(PathBuf::from(cmd));
        let mut runner = |_: &Path, _: &[String]| panic!("list must never run agent CLIs");

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(&[], &env, &mut runner, &mut out, &mut err);
        assert_eq!(rc, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("claude mcp get vmmate"), "{text}");
        assert!(text.contains("connected: unknown"), "{text}");
        assert!(
            text.contains("connected to another copy: /old/path/vmmate"),
            "{text}"
        );
        assert!(text.contains("vmmate agents add claude-code"), "{text}");
        assert!(!text.contains('\u{2014}'), "em dash found in list output");

        // JSON mode
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(&s_args(&["--json"]), &env, &mut runner, &mut out, &mut err);
        assert_eq!(rc, 0);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["server"]["name"], "vmmate");
        assert_eq!(parsed["server"]["command"], cmd);
        let agents = parsed["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 10);
        let find = |id: &str| agents.iter().find(|a| a["id"] == id).unwrap();
        assert_eq!(find("claude-code")["found"], true);
        assert_eq!(find("claude-code")["connected"], "unknown");
        assert_eq!(find("cursor")["found"], true);
        assert_eq!(find("cursor")["connected"], "yes");
        assert_eq!(find("claude-desktop")["connected"], "other");
        assert_eq!(
            find("claude-desktop")["connected_command"],
            "/old/path/vmmate"
        );
        assert_eq!(find("codex")["found"], false);
    }

    #[test]
    fn show_prints_command_json_cursor_link_and_other() {
        let sb = TempSandbox::new("show");
        let cmd = "/Applications/My VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));
        let mut runner = |_: &Path, _: &[String]| panic!("show must never run anything");

        // Cursor show includes deeplink and config JSON, changes nothing.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["show", "cursor"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("cursor://anysphere.cursor-deeplink/mcp/install?name=vmmate&config=")
        );
        assert!(!sb.home.join(".cursor/mcp.json").exists());

        // `other` prints generic mcpServers JSON.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["show", "other"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            parsed,
            json!({"mcpServers": {"vmmate": {"command": cmd, "args": ["mcp"]}}})
        );

        // `--json` on show
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["show", "claude-code", "--json"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["id"], "claude-code");
        assert_eq!(parsed["argv"][0], "claude");
        assert_eq!(parsed["argv"][7], cmd);
    }

    #[test]
    fn unknown_agent_and_bad_usage_exit_2() {
        let sb = TempSandbox::new("usage");
        let env = sb.env(PathBuf::from("/usr/local/bin/vmmate"));
        let mut runner = |_: &Path, _: &[String]| panic!("must not run");

        for bad in [
            s_args(&["add", "no-such-agent"]),
            s_args(&["remove", "no-such-agent"]),
            s_args(&["show", "no-such-agent"]),
            s_args(&["add"]),
            s_args(&["remove"]),
            s_args(&["show"]),
            s_args(&["bogus"]),
            s_args(&["add", "other"]),
            s_args(&["remove", "other"]),
            s_args(&["add", "claude-code", "--json"]),
        ] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let rc = run_cli(&bad, &env, &mut runner, &mut out, &mut err);
            assert_eq!(rc, 2, "expected exit 2 for {bad:?}");
        }
    }

    #[test]
    fn json_keeps_first_backup_and_extra_fields_on_existing_vmmate_entry() {
        let sb = TempSandbox::new("json-backup-and-fields");
        let cmd1 = "/old/vmmate";
        let cmd2 = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let cfg = sb.home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        let original = serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "vmmate": {
                    "command": cmd1,
                    "args": ["mcp", "--tools", "all"],
                    "env": {"VMMATE_HOME": "/custom"},
                    "disabled": false
                }
            }
        }))
        .unwrap();
        std::fs::write(&cfg, &original).unwrap();

        // First update writes the first backup and preserves extra fields on `vmmate`.
        let env2 = sb.env(PathBuf::from(cmd2));
        let mut runner = |_: &Path, _: &[String]| panic!("must not run CLI");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env2,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let bak = backup_path(&cfg);
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), original);

        let parsed: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(parsed["mcpServers"]["vmmate"]["command"], cmd2);
        assert_eq!(parsed["mcpServers"]["vmmate"]["args"], json!(["mcp"]));
        assert_eq!(
            parsed["mcpServers"]["vmmate"]["env"]["VMMATE_HOME"],
            "/custom"
        );
        assert_eq!(parsed["mcpServers"]["vmmate"]["disabled"], false);

        // Status recognizes it as Connected even with extra fields, and re-running add is a no-op.
        assert_eq!(
            json_connection_status(&sb.home, &cfg, cmd2),
            ConnectionStatus::Connected
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "cursor"]),
            &env2,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("already connected")
        );

        // A later edit (removing vmmate) must keep the first .vmmate-backup untouched.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["remove", "cursor"]),
            &env2,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 0, "stderr: {}", String::from_utf8_lossy(&err));
        assert_eq!(
            std::fs::read_to_string(&bak).unwrap(),
            original,
            "first backup must never be overwritten"
        );
    }

    #[test]
    fn write_atomic_refuses_when_file_changed_before_rename() {
        let sb = TempSandbox::new("json-changed");
        let cfg = sb.home.join(".cursor/mcp.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();

        // Present file modified before rename -> refused and concurrent write kept.
        std::fs::write(&cfg, b"{\"a\":1}\n").unwrap();
        let ReadConfig::Present { stamp, .. } = read_config_file(&sb.home, &cfg).unwrap() else {
            panic!("expected Present");
        };
        std::fs::write(&cfg, b"{\"a\":1,\"b\":2}\n").unwrap();
        let err = write_atomic(&cfg, b"{\"stale\":true}\n", 0o600, &stamp).unwrap_err();
        assert_eq!(err, "the file changed meanwhile: run the command again");
        assert_eq!(std::fs::read(&cfg).unwrap(), b"{\"a\":1,\"b\":2}\n");

        // Missing file created before rename -> refused and concurrent file kept.
        let cfg2 = sb.home.join(".cursor/other.json");
        std::fs::write(&cfg2, b"{\"fresh\":1}\n").unwrap();
        let err2 =
            write_atomic(&cfg2, b"{\"stale\":true}\n", 0o600, &FileStamp::Missing).unwrap_err();
        assert_eq!(err2, "the file changed meanwhile: run the command again");
        assert_eq!(std::fs::read(&cfg2).unwrap(), b"{\"fresh\":1}\n");

        // Unchanged file succeeds.
        let ReadConfig::Present { stamp: s2, .. } = read_config_file(&sb.home, &cfg2).unwrap()
        else {
            panic!("expected Present");
        };
        write_atomic(&cfg2, b"{\"updated\":true}\n", 0o600, &s2).unwrap();
        assert_eq!(std::fs::read(&cfg2).unwrap(), b"{\"updated\":true}\n");
    }

    #[test]
    fn cli_add_after_already_exists_handles_remove_and_second_add_failures() {
        let sb = TempSandbox::new("cli-already-fail");
        sb.make_exe(&sb.bin, "claude");
        let cmd = "/Applications/VMMate.app/Contents/MacOS/vmmate";
        let env = sb.env(PathBuf::from(cmd));

        // 1. Remove fails: do not call add again, print remove's output, exit 1.
        let mut calls: Vec<Vec<String>> = Vec::new();
        let mut runner = |_: &Path, a: &[String]| {
            calls.push(a.to_vec());
            if calls.len() == 1 {
                Ok(CmdOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "MCP server vmmate already exists".to_string(),
                    timed_out: false,
                })
            } else {
                Ok(CmdOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "remove failed: config locked".to_string(),
                    timed_out: false,
                })
            }
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "claude-code"]),
            &env,
            &mut runner,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        assert_eq!(calls.len(), 2, "must not call add again after remove fails");
        assert_eq!(calls[0][1], "add");
        assert_eq!(calls[1][1], "remove");
        let err_s = String::from_utf8(err).unwrap();
        assert!(err_s.contains("remove failed: config locked"), "{err_s}");

        // 2. Remove succeeds, second add fails: say old entry was removed and print command.
        let mut calls2: Vec<Vec<String>> = Vec::new();
        let mut runner2 = |_: &Path, a: &[String]| {
            calls2.push(a.to_vec());
            match calls2.len() {
                1 => Ok(CmdOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "MCP server vmmate already exists".to_string(),
                    timed_out: false,
                }),
                2 => Ok(ok_output()),
                _ => Ok(CmdOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "add failed: permission denied".to_string(),
                    timed_out: false,
                }),
            }
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let rc = run_cli(
            &s_args(&["add", "claude-code"]),
            &env,
            &mut runner2,
            &mut out,
            &mut err,
        );
        assert_eq!(rc, 1);
        assert_eq!(calls2.len(), 3);
        let err_s = String::from_utf8(err).unwrap();
        assert!(err_s.contains("add failed: permission denied"), "{err_s}");
        assert!(err_s.contains("was removed"), "{err_s}");
        assert!(err_s.contains("claude mcp add"), "{err_s}");
        assert!(err_s.contains(cmd), "{err_s}");
    }

    #[test]
    fn add_prints_agent_licence_line_once_on_success_and_never_on_failure() {
        let sb = TempSandbox::new("licence-line");
        sb.make_exe(&sb.bin, "claude");
        let env = sb.env(PathBuf::from(
            "/Applications/VMMate.app/Contents/MacOS/vmmate",
        ));
        let count = |out: Vec<u8>| {
            String::from_utf8(out)
                .unwrap()
                .lines()
                .filter(|&l| l == AGENT_LICENCE_LINE)
                .count()
        };

        let mut no_cli = |_: &Path, _: &[String]| panic!("must not run CLI for cursor");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_cli(
                &s_args(&["add", "cursor"]),
                &env,
                &mut no_cli,
                &mut out,
                &mut err
            ),
            0
        );
        assert_eq!(count(out), 1);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_cli(
                &s_args(&["add", "cursor"]),
                &env,
                &mut no_cli,
                &mut out,
                &mut err
            ),
            0
        );
        assert_eq!(count(out), 1);

        let mut ok_cli = |_: &Path, _: &[String]| Ok(ok_output());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_cli(
                &s_args(&["add", "claude-code"]),
                &env,
                &mut ok_cli,
                &mut out,
                &mut err
            ),
            0
        );
        assert_eq!(count(out), 1);

        let mut calls = 0usize;
        let mut retry_cli = |_: &Path, _: &[String]| {
            calls += 1;
            if calls == 1 {
                Ok(CmdOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "MCP server vmmate already exists".to_string(),
                    timed_out: false,
                })
            } else {
                Ok(ok_output())
            }
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_cli(
                &s_args(&["add", "claude-code"]),
                &env,
                &mut retry_cli,
                &mut out,
                &mut err
            ),
            0
        );
        assert_eq!(count(out), 1);

        let mut fail_cli = |_: &Path, _: &[String]| {
            Ok(CmdOutput {
                status: Some(1),
                stdout: String::new(),
                stderr: "boom".to_string(),
                timed_out: false,
            })
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_cli(
                &s_args(&["add", "claude-code"]),
                &env,
                &mut fail_cli,
                &mut out,
                &mut err
            ),
            1
        );
        assert_eq!(count(out), 0);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_cli(
                &s_args(&["add", "other"]),
                &env,
                &mut fail_cli,
                &mut out,
                &mut err
            ),
            2
        );
        assert_eq!(count(out), 0);
    }
}
