#!/usr/bin/env python3
"""agent-catalogs.py: the agent catalog listings, generated and validated offline (block AC1).

One source of truth, packaging/agents/catalog.toml, gives every listing: the MCP Registry server.json,
the MCP Bundle (.mcpb) manifest, the Claude Code plugin marketplace and plugin, the Claude Desktop
config snippet, the Cursor and VS Code install links, the launcher's constants
(crates/vmmate-mcplaunch/src/catalog.rs) and the generated sections of docs/agents/catalogs.md.
packaging/agents/annotations.json proposes one MCP tool annotation set per tool of
crates/vmmate/src/mcp.rs (read as text, never edited). Nothing is submitted or published.

  agent-catalogs.py              check: every generated file is current and valid (the pregate stage)
  agent-catalogs.py --write      regenerate the files
  agent-catalogs.py --selftest   the validators' own tests (stdlib only, in memory), then the check
  agent-catalogs.py --release    the check, then fail while a release decision is pending
  agent-catalogs.py --launcher BIN --out DIR
                                 build the real .mcpb with a signed launcher and its server.json in DIR

server.json and the MCPB manifest are validated against their published JSON Schemas (vendored in
packaging/agents/schemas/, sha256-pinned below); the plugin, marketplace and links against the rules
their documentation states (docs/agents/catalogs.md names the pages). Python 3.9 compatible.
"""
import base64
import hashlib
import io
import json
import os
import re
import sys
import urllib.parse
import zipfile

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
CATALOG = "packaging/agents/catalog.toml"
ANNOTATIONS = "packaging/agents/annotations.json"
GEN = "packaging/agents/generated"
DOC = "docs/agents/catalogs.md"
LAUNCH_RS = "crates/vmmate-mcplaunch/src/catalog.rs"
MCP_RS = "crates/vmmate/src/mcp.rs"
STEAMLOGIN_RS = "crates/vmmate/src/steamlogin.rs"
MODEL_RS = "crates/vmmate-statusbar/src/model.rs"
PACKAGE_SH = "scripts/package.sh"
POLICY_RS = "crates/vmmate-update/src/policy.rs"
SCHEMAS = {
    "server": ("packaging/agents/schemas/server.schema.2025-12-11.json",
               "3fba09590c99f61735d234822279f4223fab9e300c0a81e81c91ab62a4114de0",
               "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json"),
    "mcpb": ("packaging/agents/schemas/mcpb-manifest-v0.3.schema.json",
             "3a0ac9d845711a1b9b17dfa5a52f8b60628239d6a86a9db417206a9efc78592d",
             "https://raw.githubusercontent.com/modelcontextprotocol/mcpb/70fe3b34cd6dff1b3bba046638edc72a6467a4fb/schemas/mcpb-manifest-v0.3.schema.json"),
}
LAUNCHER = "vmmate-mcplaunch"
DOLLAR = "$"
# The dry build's stand-in for the signed launcher (the real one is built and signed on the Mac).
PLACEHOLDER_LAUNCHER = b"#!/bin/sh\necho 'vmmate-mcplaunch placeholder: build the signed launcher on the Mac' >&2\nexit 1\n"
ANNOTATION_KEYS = ("title", "readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint")
# Claude Code's reserved marketplace names (code.claude.com/docs/en/plugins/marketplace-reference).
RESERVED_MARKETPLACES = {
    "claude-code-marketplace", "claude-code-plugins", "claude-plugins-official", "anthropic-marketplace",
    "anthropic-plugins", "agent-skills", "anthropic-agent-skills", "life-sciences", "knowledge-work-plugins",
    "claude-for-legal", "claude-for-financial-services", "financial-services-plugins", "first-party-plugins",
    "claude-tag-plugins", "claude-community", "claude-plugins-community", "healthcare",
    "anthropic-plugin-directory", "claude-plugin-directory", "inline", "builtin", "skills-dir", "synced",
    "claude-plugin-test", "npm", "pip", "uv", "cargo", "github", "gh", "constructor", "hasownproperty",
    "isprototypeof", "propertyisenumerable", "tolocalestring", "tostring", "valueof",
}
BEGIN = "<!-- agent-catalogs:begin %s -->"
END = "<!-- agent-catalogs:end %s -->"
BT = chr(96)
FENCE = BT * 3


class Fail(Exception):
    pass


def read(path, root=ROOT):
    with open(os.path.join(root, path), encoding="utf-8") as f:
        return f.read()


# ---------- the TOML subset ----------

def parse_toml(text):
    """Tables ([a] and [a.b]), basic strings and arrays of basic strings, # comments. Anything else fails."""
    doc, cur = {}, None
    for n, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        m = re.fullmatch(r"\[([A-Za-z0-9_]+(?:\.[A-Za-z0-9_]+)*)\]", line)
        if m:
            cur = doc
            for part in m.group(1).split("."):
                cur = cur.setdefault(part, {})
                if not isinstance(cur, dict):
                    raise Fail("%s:%d: table %s redefines a value" % (CATALOG, n, m.group(1)))
            continue
        m = re.fullmatch(r"([A-Za-z0-9_]+)\s*=\s*(.+)", line)
        if not m or cur is None:
            raise Fail("%s:%d: not a key = value line inside a table" % (CATALOG, n))
        key, val = m.group(1), m.group(2).strip()
        if key in cur:
            raise Fail("%s:%d: duplicate key %s" % (CATALOG, n, key))
        cur[key] = _toml_value(val, n)
    return doc


_STR = r'"(?:[^"\\\n]|\\["\\])*"'


def _toml_value(val, n):
    if re.fullmatch(_STR, val):
        return _unstr(val)
    if re.fullmatch(r"\[\s*(?:%s\s*(?:,\s*%s\s*)*,?\s*)?\]" % (_STR, _STR), val):
        return [_unstr(s) for s in re.findall(_STR, val)]
    raise Fail("%s:%d: only strings and arrays of strings are supported" % (CATALOG, n))


def _unstr(s):
    return re.sub(r'\\(["\\])', r"\1", s[1:-1])


# ---------- reading the catalog and the sources it names ----------

def load(root=ROOT):
    cat = parse_toml(read(CATALOG, root))
    for section in ("strings", "app", "publisher", "pending"):
        if section not in cat:
            raise Fail("%s: no [%s]" % (CATALOG, section))
    for key in ("name", "description"):
        if key not in cat["strings"]:
            raise Fail("%s: no [strings.%s]" % (CATALOG, key))
    m = re.search(r'(?m)^\[package\]\n(?:.*\n)*?version = "([^"]+)"', read(cat["app"]["version_from"], root))
    if not m:
        raise Fail("%s: no package version" % cat["app"]["version_from"])
    cat["version"] = m.group(1)
    policy = read(POLICY_RS, root)
    oids = dict(re.findall(r'const (OID_DEVELOPER_ID_(?:CA|LEAF)): &str = "([0-9.]+)";', policy))
    if set(oids) != {"OID_DEVELOPER_ID_CA", "OID_DEVELOPER_ID_LEAF"}:
        raise Fail("%s: the Developer ID OIDs moved" % POLICY_RS)
    a = cat["app"]
    cat["requirement"] = (
        'identifier "%s" and anchor apple generic and certificate 1[field.%s] exists and certificate '
        'leaf[field.%s] exists and certificate leaf[subject.OU] = "%s"'
        % (a["bundle_id"], oids["OID_DEVELOPER_ID_CA"], oids["OID_DEVELOPER_ID_LEAF"], a["team_id"]))
    return cat


def source_findings(cat, root=ROOT):
    """Product strings must be verbatim in their sources; the app facts must match package.sh and the menu."""
    out = []
    for key, s in sorted(cat["strings"].items()):
        if s["text"] not in read(s["source"], root):
            out.append("[strings.%s] %r is not in %s" % (key, s["text"], s["source"]))
    a = cat["app"]
    pkg = read(PACKAGE_SH, root)
    if "BUNDLE_ID=" + DOLLAR + "{VMM_PKG_BUNDLE_ID:-%s}" % a["bundle_id"] not in pkg:
        out.append("[app] bundle_id %s is not package.sh's default" % a["bundle_id"])
    if "(%s)}" % a["team_id"] not in pkg:
        out.append("[app] team_id %s is not in package.sh's default signing identity" % a["team_id"])
    model = read(MODEL_RS, root)
    if 'format!("claude mcp add --scope user %s -- {quoted} %s")' % (a["server_key"], " ".join(a["args"])) not in model:
        out.append("[app] server_key/args no longer match the command of the menu's Connect AI Agent (%s)" % MODEL_RS)
    if 'TEST_HOOKS_MARKER: &str = "vmmate-mcplaunch test-hooks build"' not in read("crates/vmmate-mcplaunch/src/lib.rs", root):
        out.append("crates/vmmate-mcplaunch/src/lib.rs: TEST_HOOKS_MARKER is not the string --launcher refuses")
    if not re.fullmatch(r"[0-9]{12}", a.get("min_bundle_version", "")):
        out.append("[app] min_bundle_version must be a YYYYMMDDHHMM build stamp")
    if not a["bundle"].endswith(".app") or not a["bundle"].startswith("/"):
        out.append("[app] bundle must be an absolute .app path")
    if not all(f.endswith(".app") and (f.startswith("/") or f.startswith("~/")) for f in a.get("fallbacks", [])):
        out.append("[app] fallbacks must be absolute or ~/ .app paths")
    return out


def mcp_tools(root=ROOT):
    """(every tool mcp.rs can list, the release set): the golden test's names (the release build's
    catalogue, pinned by tool_catalogue_golden), plus tools_with's conditional tools and the
    steam-login feature's tool."""
    src = read(MCP_RS, root)
    g = src.find("fn tool_catalogue_golden")
    if g < 0:
        raise Fail("%s: no tool_catalogue_golden test" % MCP_RS)
    body = src[g:src.find("assert_eq!(got, want)", g)]
    release = re.findall(r'\(\s*"([a-z0-9_]+)",\s*vec!\[', body)
    if not release:
        raise Fail("%s: tool_catalogue_golden lists no tools" % MCP_RS)
    t = src.find("pub fn tools_with")
    conditional = re.findall(r'\bt\(\s*"([a-z0-9_]+)"', src[t:g])
    steam = re.findall(r'"name":\s*"([a-z0-9_]+)"', read(STEAMLOGIN_RS, root))
    every = list(release)
    for n in conditional + steam:
        if n not in every:
            every.append(n)
    return every, [n for n in release if n not in steam]


def annotation_findings(ann, every):
    out = []
    tools = ann.get("tools", {})
    for n in every:
        a = tools.get(n)
        if a is None:
            out.append("annotations.json: tool %s has no annotations" % n)
            continue
        if sorted(a) != sorted(ANNOTATION_KEYS):
            out.append("annotations.json: %s must set exactly %s" % (n, ", ".join(ANNOTATION_KEYS)))
            continue
        if not isinstance(a["title"], str) or not a["title"].strip():
            out.append("annotations.json: %s has no title" % n)
        if not all(isinstance(a[k], bool) for k in ANNOTATION_KEYS[1:]):
            out.append("annotations.json: %s hints must be true or false" % n)
        elif a["readOnlyHint"] and a["destructiveHint"]:
            out.append("annotations.json: %s is read-only and destructive" % n)
    for n in sorted(set(tools) - set(every)):
        out.append("annotations.json: %s is not a tool of %s" % (n, MCP_RS))
    return out


# ---------- the listings ----------

def cli_path(cat):
    return cat["app"]["bundle"] + "/" + cat["app"]["cli"]


def shell_quote(p):
    """The menu's quoting (model.rs mcp_command): bare when every character is safe, else single quotes."""
    if all(c.isascii() and (c.isalnum() or c in "/._-+") for c in p):
        return p
    return "'" + p.replace("'", "'\\''") + "'"


def stdio_config(cat):
    return {"command": cli_path(cat), "args": list(cat["app"]["args"])}


def compact(obj):
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False)


def pretty(obj):
    return json.dumps(obj, indent=2, ensure_ascii=False) + "\n"


def mcpb_name(cat):
    return "%s-mcp-%s.mcpb" % (cat["app"]["server_key"], cat["version"])


def mcpb_manifest(cat):
    s, a, f = cat["strings"], cat["app"], cat["publisher"]
    return {
        "manifest_version": "0.3",
        "name": a["server_key"],
        "display_name": s["name"]["text"],
        "version": cat["version"],
        "description": s["description"]["text"],
        "author": {"name": f["author"]},
        "homepage": f["download_page"],
        "license": f["license"],
        "privacy_policies": [f["privacy_policy"]],
        "server": {
            "type": "binary",
            "entry_point": "server/" + LAUNCHER,
            "mcp_config": {"command": DOLLAR + "{__dirname}/server/" + LAUNCHER, "args": []},
        },
        "tools_generated": True,
        "compatibility": {"platforms": ["darwin"]},
    }


def build_mcpb(manifest, launcher):
    """A deterministic .mcpb: stored entries (no compressor version in the hash), fixed times, the
    launcher 0755."""
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_STORED) as z:
        for name, data, mode in (("manifest.json", pretty(manifest).encode(), 0o100644),
                                 ("server/" + LAUNCHER, launcher, 0o100755)):
            info = zipfile.ZipInfo(name, date_time=(1980, 1, 1, 0, 0, 0))
            info.external_attr = mode << 16
            info.create_system = 3
            z.writestr(info, data)
    return buf.getvalue()


def server_json(cat, sha):
    s, f = cat["strings"], cat["publisher"]
    return {
        "$schema": SCHEMAS["server"][2],
        "name": f["registry_name"],
        "title": s["name"]["text"],
        "description": s["description"]["text"],
        "version": cat["version"],
        "websiteUrl": f["download_page"],
        "packages": [{
            "registryType": "mcpb",
            "identifier": "%s/v%s/%s" % (f["release_download_base"], cat["version"], mcpb_name(cat)),
            "version": cat["version"],
            "fileSha256": sha,
            "transport": {"type": "stdio"},
        }],
    }


def links(cat):
    key = cat["app"]["server_key"]
    cfg = stdio_config(cat)
    vs = dict({"name": key, "type": "stdio"}, **cfg)
    return {
        "claude_code": "claude mcp add --scope user %s -- %s %s" % (key, shell_quote(cli_path(cat)), " ".join(cat["app"]["args"])),
        "cursor": "cursor://anysphere.cursor-deeplink/mcp/install?name=%s&config=%s" % (
            urllib.parse.quote(key, safe=""), urllib.parse.quote(base64.b64encode(compact(cfg).encode()).decode(), safe="")),
        "vscode": "vscode:mcp/install?" + urllib.parse.quote(compact(vs), safe=""),
        "vscode_cli": "code --add-mcp " + shell_quote(compact(vs)),
        "vscode_registry": "vscode:mcp/by-name/" + cat["publisher"]["registry_name"],
        "claude_desktop_mcpb": mcpb_name(cat),
    }


def plugin_readme(cat):
    s, f = cat["strings"], cat["publisher"]
    cmd = BT + shell_quote(cli_path(cat)) + " " + " ".join(cat["app"]["args"]) + BT
    return (
        "# %s\n\n%s.\n\n"
        "This plugin adds %s's MCP server to Claude Code. It runs the command of the installed app,\n"
        "%s, so %s must be installed on this Mac first (%s). When the app is in another folder, choose\n"
        "\"Connect AI Agent…\" in its menu instead of using this plugin.\n\n"
        "## Privacy Policy\n\n%s\n"
        % (s["name"]["text"], s["description"]["text"], s["name"]["text"], cmd, s["name"]["text"],
           f["download_page"], f["privacy_policy"]))


def rust_str(s):
    return json.dumps(s, ensure_ascii=False)


def rust_arr(xs):
    return "&[" + ", ".join(rust_str(x) for x in xs) + "]"


def launcher_rs(cat):
    a = cat["app"]
    return (
        "//! Generated by scripts/agent-catalogs.py from packaging/agents/catalog.toml: do not edit.\n\n"
        "/// The product name.\npub const PRODUCT: &str = %s;\n"
        "/// The app's bundle id (scripts/package.sh).\npub const BUNDLE_ID: &str = %s;\n"
        "/// The app bundles to try, in order (\"~/\" is the user's home).\npub const APPS: &[&str] = %s;\n"
        "/// The CLI inside the bundle.\npub const CLI: &str = %s;\n"
        "/// The CLI's arguments that start the MCP server.\npub const CLI_ARGS: &[&str] = %s;\n"
        "/// Where the no-app error sends the person.\npub const DOWNLOAD_PAGE: &str = %s;\n"
        "/// The code requirement the app's signature must satisfy (vmmate-update's release policy).\n"
        "pub const REQUIREMENT: &str = %s;\n"
        "/// The product variables passed on to the server.\npub const ENV_KEEP: &[&str] = %s;\n"
        "/// The oldest app build (CFBundleVersion) the launcher runs.\npub const MIN_BUNDLE_VERSION: u64 = %s;\n"
        % (rust_str(cat["strings"]["name"]["text"]), rust_str(a["bundle_id"]),
           rust_arr([a["bundle"]] + a.get("fallbacks", [])), rust_str(a["cli"]), rust_arr(a["args"]),
           rust_str(cat["publisher"]["download_page"]), rust_str(cat["requirement"]), rust_arr(a["env_keep"]),
           a["min_bundle_version"]))


def pending(cat):
    """Pending release decisions: [pending] entries and .invalid placeholders."""
    out = ["%s: %s" % (k, v) for k, v in sorted(cat["pending"].items())]
    for k, v in sorted(cat["publisher"].items()):
        if ".invalid" in v and k not in cat["pending"]:
            out.append("%s: still a placeholder (%s)" % (k, v))
    return out


def code(s):
    return BT + s + BT


def yn(b):
    return "yes" if b else "no"


def doc_sections(cat, ann, release, files):
    lk = links(cat)
    cli = code(cli_path(cat))
    f = cat["publisher"]
    install = [
        "| client | how | what it runs |", "|---|---|---|",
        "| Claude Code | %s | %s |" % (code(lk["claude_code"]), cli),
        "| Claude Code plugin | %s, then %s | %s |" % (
            code("claude plugin marketplace add " + f["marketplace_repo"]),
            code("claude plugin install %s@%s" % (cat["app"]["server_key"], f["marketplace_name"])), cli),
        "| Claude Desktop | open %s | %s, which execs %s |" % (code(lk["claude_desktop_mcpb"]), code(LAUNCHER), cli),
        "| Claude Desktop, by hand | the entry of %s | %s |" % (code("generated/claude-desktop/claude_desktop_config.json"), cli),
        "| Cursor | the %s link of %s | %s |" % (code("cursor"), code("generated/install-links.json"), cli),
        "| VS Code | the %s link of %s, or %s | %s |" % (code("vscode"), code("generated/install-links.json"), code("vscode_cli"), cli),
        "| MCP Registry clients | %s, once published | %s, which execs %s |" % (code(f["registry_name"]), code(LAUNCHER), cli),
    ]
    publisher = ["- " + p for p in pending(cat)] or ["- nothing pending"]
    tools = ann["tools"]
    rows = ["| tool | title | read-only | destructive | idempotent | open world | release build |",
            "|---|---|---|---|---|---|---|"]
    for n in sorted(tools):
        a = tools[n]
        rows.append("| %s | %s | %s | %s | %s | %s | %s |" % (
            code(n), a["title"], yn(a["readOnlyHint"]), yn(a["destructiveHint"]), yn(a["idempotentHint"]),
            yn(a["openWorldHint"]), yn(n in release)))
    listing = ["| file | sha256 (first 16) |", "|---|---|"] + [
        "| %s | %s |" % (code(p[len(GEN) + 1:]), code(hashlib.sha256(files[p].encode()).hexdigest()[:16]))
        for p in sorted(files) if p.startswith(GEN)]
    return {"install": install, "publisher": publisher, "annotations": rows, "files": listing}


def generate(cat, ann, release, launcher=PLACEHOLDER_LAUNCHER):
    """Every generated file: ({repo path: text}, the .mcpb bytes)."""
    manifest = mcpb_manifest(cat)
    mcpb = build_mcpb(manifest, launcher)
    sha = hashlib.sha256(mcpb).hexdigest()
    p = GEN + "/claude-plugin"
    key = cat["app"]["server_key"]
    desc = cat["strings"]["description"]["text"]
    plugin_dir = "%s/plugins/%s" % (p, key)
    files = {
        GEN + "/registry/server.json": pretty(server_json(cat, sha)),
        GEN + "/mcpb/manifest.json": pretty(manifest),
        GEN + "/install-links.json": pretty(links(cat)),
        GEN + "/claude-desktop/claude_desktop_config.json": pretty({"mcpServers": {key: stdio_config(cat)}}),
        p + "/.claude-plugin/marketplace.json": pretty({
            "name": cat["publisher"]["marketplace_name"],
            "owner": {"name": cat["publisher"]["author"]},
            "description": desc,
            "plugins": [{"name": key, "source": "./plugins/" + key, "description": desc}],
        }),
        plugin_dir + "/.claude-plugin/plugin.json": pretty({
            "name": key,
            "displayName": cat["strings"]["name"]["text"],
            "version": cat["version"],
            "description": desc,
            "author": {"name": cat["publisher"]["author"]},
            "homepage": cat["publisher"]["download_page"],
            "license": cat["publisher"]["license"],
        }),
        plugin_dir + "/.mcp.json": pretty({"mcpServers": {key: stdio_config(cat)}}),
        plugin_dir + "/README.md": plugin_readme(cat),
        LAUNCH_RS: launcher_rs(cat),
    }
    return files, mcpb


def splice_doc(doc, sections):
    for name, lines in sections.items():
        b, e = BEGIN % name, END % name
        i, j = doc.find(b), doc.find(e)
        if i < 0 or j < i:
            raise Fail("%s: no %s ... %s markers" % (DOC, b, e))
        doc = doc[:i + len(b)] + "\n" + "\n".join(lines) + "\n" + doc[j:]
    return doc


# ---------- validation ----------

IGNORED = {"$schema", "$id", "$comment", "title", "description", "default", "example", "examples", "definitions"}
SUPPORTED = IGNORED | {"$ref", "allOf", "anyOf", "oneOf", "not", "type", "enum", "const", "properties", "required",
                       "additionalProperties", "items", "minLength", "maxLength", "pattern", "format", "minItems",
                       "maxItems", "minimum", "maximum"}
TYPES = {"object": dict, "array": list, "string": str, "boolean": bool}


def schema_keywords(schema):
    """Every keyword the schema uses: keys of schema objects, not the names inside properties or
    definitions maps, nor the values of enum, const, required and example keywords."""
    out = set()

    def walk(s):
        if isinstance(s, dict):
            for k, v in s.items():
                out.add(k)
                if k in ("properties", "definitions") and isinstance(v, dict):
                    for sub in v.values():
                        walk(sub)
                elif k not in ("enum", "const", "examples", "example", "default", "required"):
                    walk(v)
        elif isinstance(s, list):
            for v in s:
                walk(v)

    walk(schema)
    return out


def validate(inst, schema, root, path="$"):
    """Draft-07 validation for the keywords in SUPPORTED; returns error strings."""
    errs = []
    if "$ref" in schema:
        ref = schema["$ref"]
        if not ref.startswith("#/"):
            return ["%s: unsupported $ref %s" % (path, ref)]
        target = root
        for part in ref[2:].split("/"):
            target = target[part.replace("~1", "/").replace("~0", "~")]
        errs += validate(inst, target, root, path)
    for sub in schema.get("allOf", []):
        errs += validate(inst, sub, root, path)
    if "anyOf" in schema and not any(not validate(inst, s, root, path) for s in schema["anyOf"]):
        errs.append("%s: matches none of anyOf" % path)
    if "oneOf" in schema and sum(1 for s in schema["oneOf"] if not validate(inst, s, root, path)) != 1:
        errs.append("%s: does not match exactly one of oneOf" % path)
    if "not" in schema and not validate(inst, schema["not"], root, path):
        errs.append("%s: matches a 'not' schema" % path)
    t = schema.get("type")
    if t is not None:
        ts = t if isinstance(t, list) else [t]
        if not any(_is_type(inst, x) for x in ts):
            return errs + ["%s: is not %s" % (path, "/".join(ts))]
    if "enum" in schema and inst not in schema["enum"]:
        errs.append("%s: %r is not one of %s" % (path, inst, schema["enum"]))
    if "const" in schema and inst != schema["const"]:
        errs.append("%s: %r is not %r" % (path, inst, schema["const"]))
    if isinstance(inst, str):
        if len(inst) < schema.get("minLength", 0):
            errs.append("%s: shorter than %d" % (path, schema["minLength"]))
        if "maxLength" in schema and len(inst) > schema["maxLength"]:
            errs.append("%s: longer than %d" % (path, schema["maxLength"]))
        if "pattern" in schema and not re.search(schema["pattern"], inst):
            errs.append("%s: %r does not match %s" % (path, inst, schema["pattern"]))
        fmt = schema.get("format")
        if fmt == "uri" and not re.match(r"^[A-Za-z][A-Za-z0-9+.-]*:[^\s]+$", inst):
            errs.append("%s: %r is not a URI" % (path, inst))
        if fmt == "email" and not re.match(r"^[^@\s]+@[^@\s]+$", inst):
            errs.append("%s: %r is not an email address" % (path, inst))
    if isinstance(inst, (int, float)) and not isinstance(inst, bool):
        if "minimum" in schema and inst < schema["minimum"]:
            errs.append("%s: below %s" % (path, schema["minimum"]))
        if "maximum" in schema and inst > schema["maximum"]:
            errs.append("%s: above %s" % (path, schema["maximum"]))
    if isinstance(inst, list):
        if len(inst) < schema.get("minItems", 0):
            errs.append("%s: fewer than %d items" % (path, schema["minItems"]))
        if "maxItems" in schema and len(inst) > schema["maxItems"]:
            errs.append("%s: more than %d items" % (path, schema["maxItems"]))
        if isinstance(schema.get("items"), dict):
            for i, v in enumerate(inst):
                errs += validate(v, schema["items"], root, "%s[%d]" % (path, i))
    if isinstance(inst, dict):
        props = schema.get("properties", {})
        for k in schema.get("required", []):
            if k not in inst:
                errs.append("%s: missing %s" % (path, k))
        for k, v in inst.items():
            if k in props:
                errs += validate(v, props[k], root, "%s.%s" % (path, k))
            elif schema.get("additionalProperties") is False:
                errs.append("%s: unknown key %s" % (path, k))
            elif isinstance(schema.get("additionalProperties"), dict):
                errs += validate(v, schema["additionalProperties"], root, "%s.%s" % (path, k))
    return errs


def _is_type(inst, t):
    if t == "integer":
        return isinstance(inst, int) and not isinstance(inst, bool)
    if t == "number":
        return isinstance(inst, (int, float)) and not isinstance(inst, bool)
    if t == "null":
        return inst is None
    return isinstance(inst, TYPES[t])


def load_schema(kind, root=ROOT):
    path, sha, _ = SCHEMAS[kind]
    with open(os.path.join(root, path), "rb") as f:
        data = f.read()
    if hashlib.sha256(data).hexdigest() != sha:
        raise Fail("%s: sha256 is not the pinned %s" % (path, sha))
    schema = json.loads(data)
    unsupported = schema_keywords(schema) - SUPPORTED
    if unsupported:
        raise Fail("%s uses keywords this validator does not implement: %s" % (path, ", ".join(sorted(unsupported))))
    return schema


def readme_words(text):
    out, fenced = 0, False
    for line in text.splitlines():
        if line.strip().startswith(FENCE):
            fenced = not fenced
            continue
        if not fenced:
            out += len(re.findall(r"[A-Za-z0-9][\w'.-]*", re.sub(BT + "[^" + BT + "]*" + BT, " ", line)))
    return out


def listing_findings(files, cat, schemas, mcpb):
    """Every catalog's rules, on the generated files (in memory)."""
    out = []

    def j(p):
        return json.loads(files[p])

    server = j(GEN + "/registry/server.json")
    out += ["server.json " + e for e in validate(server, schemas["server"], schemas["server"])]
    for i, pkg in enumerate(server.get("packages", [])):
        if pkg.get("registryType") == "mcpb":
            ident = pkg.get("identifier", "")
            if not re.match(r"^https://(github\.com|gitlab\.com)/[^/]+/[^/]+/(-/)?releases/download/", ident):
                out.append("server.json packages[%d]: an mcpb identifier must be a GitHub or GitLab release URL" % i)
            if "mcp" not in ident:
                out.append("server.json packages[%d]: an mcpb identifier must contain \"mcp\"" % i)
            if pkg.get("fileSha256") != hashlib.sha256(mcpb).hexdigest():
                out.append("server.json packages[%d]: fileSha256 is not the .mcpb's" % i)
    manifest = j(GEN + "/mcpb/manifest.json")
    out += ["manifest.json " + e for e in validate(manifest, schemas["mcpb"], schemas["mcpb"])]
    entry = manifest.get("server", {}).get("entry_point")
    with zipfile.ZipFile(io.BytesIO(mcpb)) as z:
        names = z.namelist()
        if "manifest.json" not in names or json.loads(z.read("manifest.json")) != manifest:
            out.append(".mcpb: manifest.json is not the generated manifest")
        if entry not in names:
            out.append(".mcpb: no entry point %s" % entry)
        elif (z.getinfo(entry).external_attr >> 16) & 0o111 == 0:
            out.append(".mcpb: %s is not executable" % entry)
    if manifest.get("server", {}).get("mcp_config", {}).get("command") != DOLLAR + "{__dirname}/" + str(entry):
        out.append("manifest.json: mcp_config.command does not start the entry point")
    p = GEN + "/claude-plugin"
    mk = j(p + "/.claude-plugin/marketplace.json")
    name = mk.get("name", "")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name) or ".." in name:
        out.append("marketplace.json: name %r is not a valid marketplace name" % name)
    folded = re.sub(r"[^a-z0-9_]", "-", name.lower().rstrip("."))
    if folded in RESERVED_MARKETPLACES or name.lower() in RESERVED_MARKETPLACES or name.lower().startswith("claudeai-"):
        out.append("marketplace.json: name %r is reserved" % name)
    if not isinstance(mk.get("owner"), dict) or not mk["owner"].get("name"):
        out.append("marketplace.json: owner.name is required")
    for e in mk.get("plugins", []):
        src = e.get("source", "")
        if not isinstance(src, str) or not src.startswith("./") or ".." in src or "\\" in src:
            out.append("marketplace.json: plugin %s source must be ./relative without .." % e.get("name"))
            continue
        d = p + "/" + src[2:]
        pj_path = d + "/.claude-plugin/plugin.json"
        if pj_path not in files:
            out.append("marketplace.json: plugin %s has no %s" % (e.get("name"), pj_path))
            continue
        pj = j(pj_path)
        if pj.get("name") != e.get("name"):
            out.append("plugin.json: name %r is not the marketplace entry's %r" % (pj.get("name"), e.get("name")))
        if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?", pj.get("name", "")):
            out.append("plugin.json: name %r is not lowercase kebab-case up to 64 characters" % pj.get("name"))
        for k in ("version", "description", "license"):
            if not pj.get(k):
                out.append("plugin.json: no %s" % k)
        if not isinstance(pj.get("author"), dict) or not pj["author"].get("name"):
            out.append("plugin.json: author.name is required")
        readme = files.get(d + "/README.md", "")
        if readme_words(readme) < 40:
            out.append("README.md: fewer than 40 words outside code blocks (the plugin directory blocks it)")
        if "## Privacy Policy" not in readme:
            out.append("README.md: no Privacy Policy section")
        mj = j(d + "/.mcp.json") if d + "/.mcp.json" in files else {}
        servers = mj.get("mcpServers")
        if not isinstance(servers, dict) or not servers:
            out.append(".mcp.json: no mcpServers")
            continue
        for k, s in servers.items():
            if "url" in s:
                if not str(s["url"]).startswith("https://"):
                    out.append(".mcp.json: %s url is not https" % k)
                continue
            args = s.get("args", [])
            if not isinstance(s.get("command"), str) or not isinstance(args, list) or not all(isinstance(x, str) for x in args):
                out.append(".mcp.json: %s needs a command string and string args" % k)
                continue
            if re.search(r"\$\{(?!CLAUDE_PLUGIN_ROOT\})|\$\(|[*?]", s["command"] + " ".join(args)):
                out.append(".mcp.json: %s uses a variable, substitution or wildcard" % k)
    cfg = stdio_config(cat)
    lk = j(GEN + "/install-links.json")
    m = re.fullmatch(r"cursor://anysphere\.cursor-deeplink/mcp/install\?name=([^&]+)&config=(.+)", lk.get("cursor", ""))
    try:
        ok = bool(m) and urllib.parse.unquote(m.group(1)) == cat["app"]["server_key"] and \
            json.loads(base64.b64decode(urllib.parse.unquote(m.group(2)), validate=True)) == cfg
    except ValueError:
        ok = False
    if not ok:
        out.append("install-links.json: the cursor link does not decode to the server's config")
    m = re.fullmatch(r"vscode:mcp/install\?(.+)", lk.get("vscode", ""))
    try:
        vs = json.loads(urllib.parse.unquote(m.group(1))) if m else None
    except ValueError:
        vs = None
    if not isinstance(vs, dict) or vs.get("name") != cat["app"]["server_key"] or vs.get("command") != cfg["command"] \
            or vs.get("args") != cfg["args"]:
        out.append("install-links.json: the vscode link does not decode to the server's config")
    want = "claude mcp add --scope user %s -- %s %s" % (cat["app"]["server_key"], shell_quote(cfg["command"]), " ".join(cfg["args"]))
    if lk.get("claude_code") != want:
        out.append("install-links.json: claude_code is not the menu's command")
    desk = j(GEN + "/claude-desktop/claude_desktop_config.json")
    if desk.get("mcpServers", {}).get(cat["app"]["server_key"]) != cfg:
        out.append("claude_desktop_config.json: the entry is not the server's config")
    return out


# ---------- modes ----------

def build_all(root=ROOT, launcher=PLACEHOLDER_LAUNCHER):
    cat = load(root)
    with open(os.path.join(root, ANNOTATIONS), encoding="utf-8") as f:
        ann = json.load(f)
    every, release = mcp_tools(root)
    files, mcpb = generate(cat, ann, release, launcher)
    files[DOC] = splice_doc(read(DOC, root), doc_sections(cat, ann, release, files))
    schemas = {k: load_schema(k, root) for k in SCHEMAS}
    findings = source_findings(cat, root) + annotation_findings(ann, every) + listing_findings(files, cat, schemas, mcpb)
    return cat, files, mcpb, findings


def stale(files, root=ROOT):
    out = []
    for p, text in sorted(files.items()):
        full = os.path.join(root, p)
        if not os.path.isfile(full):
            out.append("%s is missing: run scripts/agent-catalogs.py --write" % p)
            continue
        with open(full, encoding="utf-8") as f:
            if f.read() != text:
                out.append("%s is stale: run scripts/agent-catalogs.py --write" % p)
    for dirpath, _, names in os.walk(os.path.join(root, GEN)):
        for n in names:
            p = os.path.relpath(os.path.join(dirpath, n), root).replace(os.sep, "/")
            if p not in files:
                out.append("%s is not generated any more: delete it" % p)
    return out


def write(files, root=ROOT):
    for p, text in sorted(files.items()):
        full = os.path.join(root, p)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w", encoding="utf-8") as f:
            f.write(text)


def selftest():
    """Mutation tests of every check, on in-memory copies (nothing on disk changes); returns the count."""
    import copy
    cat, files, mcpb, findings = build_all()
    if findings:
        raise Fail("selftest needs a clean tree first:\n  " + "\n  ".join(findings))
    schemas = {k: load_schema(k) for k in SCHEMAS}
    with open(os.path.join(ROOT, ANNOTATIONS), encoding="utf-8") as f:
        ann = json.load(f)
    every, release = mcp_tools()
    count = [0]

    def expect(label, got, needle):
        count[0] += 1
        if not any(needle in g for g in got):
            raise Fail("selftest %s: expected a finding with %r, got %s" % (label, needle, got))

    def ok(label, cond):
        count[0] += 1
        if not cond:
            raise Fail("selftest: " + label)

    def mutated(path, fn):
        f2 = dict(files)
        obj = json.loads(f2[path])
        fn(obj)
        f2[path] = pretty(obj)
        return listing_findings(f2, cat, schemas, mcpb)

    key = cat["app"]["server_key"]
    sj = GEN + "/registry/server.json"
    expect("description over 100", mutated(sj, lambda o: o.update(description="x" * 101)), "longer than 100")
    expect("no name", mutated(sj, lambda o: o.pop("name")), "missing name")
    expect("bad name", mutated(sj, lambda o: o.update(name="no-slash")), "does not match")
    expect("not a release url", mutated(sj, lambda o: o["packages"][0].update(identifier="https://example.com/x.mcpb")), "release URL")
    expect("no mcp in url", mutated(sj, lambda o: o["packages"][0].update(
        identifier="https://github.com/a/b/releases/download/v1/x.zip")), "must contain")
    expect("wrong sha", mutated(sj, lambda o: o["packages"][0].update(fileSha256="0" * 64)), "fileSha256")
    expect("sha pattern", mutated(sj, lambda o: o["packages"][0].update(fileSha256="XYZ")), "does not match")
    mf = GEN + "/mcpb/manifest.json"
    expect("server type", mutated(mf, lambda o: o["server"].update(type="exe")), "is not one of")
    expect("unknown key", mutated(mf, lambda o: o["server"].update(colour="red")), "unknown key colour")
    expect("no author", mutated(mf, lambda o: o.pop("author")), "missing author")
    expect("platform", mutated(mf, lambda o: o["compatibility"].update(platforms=["amiga"])), "is not one of")
    p = GEN + "/claude-plugin"
    mk = p + "/.claude-plugin/marketplace.json"
    expect("reserved marketplace", mutated(mk, lambda o: o.update(name="claude.plugins.official")), "reserved")
    expect("reserved word", mutated(mk, lambda o: o.update(name="GitHub")), "reserved")
    expect("source climbs", mutated(mk, lambda o: o["plugins"][0].update(source="./../x")), "relative")
    pj = "%s/plugins/%s/.claude-plugin/plugin.json" % (p, key)
    expect("plugin name", mutated(pj, lambda o: o.update(name="Vm Mate")), "kebab-case")
    expect("no license", mutated(pj, lambda o: o.pop("license")), "no license")
    mj = "%s/plugins/%s/.mcp.json" % (p, key)
    expect("variable in command", mutated(mj, lambda o: o["mcpServers"][key].update(command=DOLLAR + "{HOME}/x")), "variable")
    expect("http url", mutated(mj, lambda o: o["mcpServers"].update(other={"type": "http", "url": "http://x"})), "not https")
    f2 = dict(files)
    f2["%s/plugins/%s/README.md" % (p, key)] = "# x\n\nToo short.\n\n" + FENCE + "\n" + "word " * 50 + "\n" + FENCE + "\n\n## Privacy Policy\n"
    expect("short readme", listing_findings(f2, cat, schemas, mcpb), "40 words")
    lk = GEN + "/install-links.json"
    expect("cursor link", mutated(lk, lambda o: o.update(cursor=o["cursor"][:-8] + "AAAAAAAA")), "cursor link")
    expect("vscode link", mutated(lk, lambda o: o.update(vscode="vscode:mcp/install?%7B%7D")), "vscode link")
    expect("claude command", mutated(lk, lambda o: o.update(claude_code="claude mcp add other -- x mcp")), "menu's command")
    expect("desktop entry", mutated(GEN + "/claude-desktop/claude_desktop_config.json",
                                    lambda o: o["mcpServers"][key].update(args=[])), "not the server's config")
    bad_mcpb = build_mcpb(dict(mcpb_manifest(cat), version="9.9.9"), PLACEHOLDER_LAUNCHER)
    expect("mcpb manifest", listing_findings(files, cat, schemas, bad_mcpb), "not the generated manifest")
    a2 = copy.deepcopy(ann)
    a2["tools"].pop(every[0])
    expect("missing annotation", annotation_findings(a2, every), "has no annotations")
    a2 = copy.deepcopy(ann)
    a2["tools"]["no_such_tool"] = dict(ann["tools"][every[0]])
    expect("extra annotation", annotation_findings(a2, every), "is not a tool")
    a2 = copy.deepcopy(ann)
    a2["tools"][every[0]].update(readOnlyHint=True, destructiveHint=True)
    expect("read-only and destructive", annotation_findings(a2, every), "read-only and destructive")
    a2 = copy.deepcopy(ann)
    a2["tools"][every[0]].pop("title")
    expect("no title", annotation_findings(a2, every), "must set exactly")
    ok("the release set is a subset of every tool, and steam_login is not released",
       set(release) <= set(every) and "steam_login" in every and "steam_login" not in release)
    c2 = copy.deepcopy(cat)
    c2["strings"]["description"]["text"] += " and more"
    expect("product string", source_findings(c2), "is not in")
    c2 = copy.deepcopy(cat)
    c2["app"]["bundle_id"] = "com.example.other"
    expect("bundle id", source_findings(c2), "bundle_id")
    c2 = copy.deepcopy(cat)
    c2["app"]["server_key"] = "other"
    expect("menu command", source_findings(c2), "Connect AI Agent")
    ok("validator rejects a wrong type",
       validate({"a": "x"}, {"type": "object", "properties": {"a": {"type": "integer"}}}, {}) != [])
    try:
        load_schema("server")
        ok("schema keyword coverage", True)
    except Fail as e:
        raise Fail("selftest: " + str(e))
    # One change reaches every generated file that carries the value, and still validates.
    for field, new in (("bundle", "/Applications/Other Name.app"), ("server_key", "othername")):
        c2 = copy.deepcopy(cat)
        old = c2["app"][field]
        c2["app"][field] = new
        g2, m2 = generate(c2, ann, release)
        for path, text in files.items():
            if path != DOC and old in text and not (field == "server_key" and path == LAUNCH_RS):
                ok("changing app.%s changes %s" % (field, path), g2.get(path) != text)
        ok("a changed app.%s validates: %s" % (field, listing_findings(g2, c2, schemas, m2)),
           not listing_findings(g2, c2, schemas, m2))
        if field == "bundle":
            ok("a path with a space is quoted as the menu quotes it",
               "'/Applications/Other Name.app/Contents/MacOS/vmmate'" in json.loads(g2[lk])["claude_code"])
    c2 = copy.deepcopy(cat)
    c2["strings"]["name"]["text"] = "othername"
    g2, _ = generate(c2, ann, release)
    for path in (sj, mf, pj, LAUNCH_RS):
        ok("changing the name changes %s" % path, g2[path] != files[path])
    ok("the .mcpb build is deterministic", build_mcpb(mcpb_manifest(cat), b"abc") == build_mcpb(mcpb_manifest(cat), b"abc"))
    ok("the catalog has placeholders, so --release fails", bool(pending(cat)))
    toml = parse_toml('[a.b]\nx = "q\\"s"\ny = ["1", "2",]\n# c\n')
    ok("TOML subset parse %r" % toml, toml == {"a": {"b": {"x": 'q"s', "y": ["1", "2"]}}})
    for bad in ('x = "1"\n', '[a]\nx = 1\n', '[a]\nx = "1"\nx = "2"\n', '[a]\nx = "1" # c\n'):
        try:
            parse_toml(bad)
            ok("TOML subset refuses %r" % bad, False)
        except Fail:
            ok("", True)
    f2 = dict(files)
    f2[lk] += " "
    ok("a changed generated file is reported stale", bool(stale(f2)))
    thin = MACHO_64_LE + CPU_TYPE_ARM64.to_bytes(4, "little") + b"\0" * 64
    x86 = MACHO_64_LE + (0x01000007).to_bytes(4, "little") + b"\0" * 64
    fat = FAT_BE[0] + (2).to_bytes(4, "big") + (0x01000007).to_bytes(4, "big") + b"\0" * 16 + \
        CPU_TYPE_ARM64.to_bytes(4, "big") + b"\0" * 16
    decided = copy.deepcopy(cat)
    decided["pending"] = {}
    decided["publisher"] = {k: v.replace(".invalid", ".example") for k, v in cat["publisher"].items()}
    ok("a thin arm64 launcher passes once decided", launcher_problems(decided, thin) == [])
    ok("a fat launcher with an arm64 slice passes", launcher_problems(decided, fat) == [])
    expect("pending decisions", launcher_problems(cat, thin), "release decision pending")
    expect("x86_64 launcher", launcher_problems(decided, x86), "not an arm64 Mach-O")
    expect("script launcher", launcher_problems(decided, PLACEHOLDER_LAUNCHER), "not an arm64 Mach-O")
    expect("test-hooks launcher", launcher_problems(decided, thin + b"vmmate-mcplaunch test-hooks build"), "test-hooks")
    c2 = copy.deepcopy(cat)
    c2["app"]["min_bundle_version"] = "1.0"
    expect("min bundle version", source_findings(c2), "min_bundle_version")
    return count[0]


MACHO_64_LE = b"\xcf\xfa\xed\xfe"
FAT_BE = (b"\xca\xfe\xba\xbe", b"\xca\xfe\xba\xbf")
CPU_TYPE_ARM64 = 0x0100000C


def launcher_problems(cat, data):
    """Why a binary may not go into a real .mcpb: release decisions still pending, not an arm64 Mach-O
    (thin, or fat with an arm64 slice), or built with the launcher's test hooks."""
    out = ["release decision pending: " + p for p in pending(cat)]
    if data[:4] == MACHO_64_LE:
        arm64 = len(data) >= 8 and int.from_bytes(data[4:8], "little") == CPU_TYPE_ARM64
    elif data[:4] in FAT_BE and len(data) >= 8:
        n = int.from_bytes(data[4:8], "big")
        step = 20 if data[:4] == FAT_BE[0] else 32
        arm64 = n < 64 and any(int.from_bytes(data[8 + i * step:12 + i * step], "big") == CPU_TYPE_ARM64
                               for i in range(n))
    else:
        arm64 = False
    if not arm64:
        out.append("the launcher is not an arm64 Mach-O executable")
    if b"vmmate-mcplaunch test-hooks build" in data:
        out.append("the launcher was built with the test-hooks feature (VMMATE_APP, no signature check)")
    return out


def main(argv):
    try:
        if argv[:1] == ["--launcher"]:
            if len(argv) != 4 or argv[2] != "--out":
                raise Fail("usage: agent-catalogs.py --launcher BIN --out DIR")
            with open(argv[1], "rb") as f:
                launcher = f.read()
            problems = launcher_problems(load(), launcher)
            if problems:
                raise Fail("refused:\n  " + "\n  ".join(problems))
            cat, files, mcpb, findings = build_all(launcher=launcher)
            if findings:
                raise Fail("\n".join(findings))
            os.makedirs(argv[3], exist_ok=True)
            with open(os.path.join(argv[3], mcpb_name(cat)), "wb") as f:
                f.write(mcpb)
            with open(os.path.join(argv[3], "server.json"), "w", encoding="utf-8") as f:
                f.write(files[GEN + "/registry/server.json"])
            print("agent-catalogs: wrote %s (sha256 %s) and server.json to %s"
                  % (mcpb_name(cat), hashlib.sha256(mcpb).hexdigest(), argv[3]))
            return 0
        if argv not in ([], ["--write"], ["--selftest"], ["--release"]):
            raise Fail(__doc__.strip())
        tests = selftest() if argv == ["--selftest"] else 0
        cat, files, mcpb, findings = build_all()
        if argv == ["--write"]:
            if findings:
                raise Fail("\n".join(findings))
            write(files)
            print("agent-catalogs: wrote %d files" % len(files))
            return 0
        findings += stale(files)
        if findings:
            raise Fail("\n".join(findings))
        if tests:
            print("agent-catalogs: selftest %d checks ok" % tests)
        if argv == ["--release"] and pending(cat):
            raise Fail("release decisions pending:\n  " + "\n  ".join(pending(cat)))
        print("agent-catalogs: OK (%d generated files valid and current)" % len(files))
        return 0
    except Fail as e:
        print("agent-catalogs: FAIL\n%s" % e, file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
