# Agent recipe v1: an SVG drawing to PNG with Inkscape, through MCP

This page is for an agent: every step names the exact MCP call, its arguments, what a good result
looks like and what to do when it is not.

**General rule:** agents accept the license of a program the person asked for, and VMMate records it as the agent's act for the person. Decline optional offers. Purchases, accounts, sign-in and activation stay with the person. Your agent accepts the license terms of programs you ask it to install.

The result of the press then has `licence_accepted`, and `run_log` keeps it. The record can miss one: a script or `cmd /c` inside Windows can accept a license unnoticed, `menu` with a button's id may too, and a program started with `run` has no live record (`recorded: false`). A silent install is recorded when it is started, also if it then fails.

One recipe, end to end: a Windows app that works on VMMate (Inkscape 1.4.4, x64, from compat-v1's
working apps), one input file (a drawing the checker makes from a seed you pick), one output a script
checks without the app (the PNG, pixel by pixel), all through VMMate's MCP server, returning the
artifact and a diagnostic trace.

The recipe uses Inkscape's command-line export, so it needs no window. The drawing has no text, and its
colours come from the seed, so a cached or copied PNG fails the check. Inkscape is GPL v2 or later; the
silent install shows no license page.

## Before you start (the person, once)

1. VMMate is installed and its MCP server is registered with your agent, e.g. Claude Code:
   `claude mcp add --scope user vmmate -- vmmate mcp`. «Connect AI Agent…» in VMMate's menu copies this line with
   the full path of the vmmate command, ready to paste into Terminal. The VMMate tools then appear in every Claude
   Code project on this Mac account (each call still asks for permission); to keep them to one project, change
   `--scope user` to `--scope project` and run the line inside the work folder (it writes .mcp.json there, and
   Claude Code asks once to approve it).
   Start the agent in the work folder (below), so it may read and write the files there.
2. A folder the agent works in, inside the person's home folder and not hidden or under ~/Library,
   e.g. `~/vmmate-recipe`. VMMate reads Mac files for `install` only inside folders the person
   shared. The agent asks with `share_request` (step 3), and the person
   chooses **Allow** in VMMate's question. VMMate must be running for that. An agent must never run
   `vmmate share` itself.
3. The checker, scripts/recipe-check-inkscape.py (Python 3, standard library only), anywhere on the Mac.

## Inputs

- The installer, pinned (the pin follows tests/compat/suite-v1.json, entry `inkscape`):
  - URL: https://media.inkscape.org/dl/resources/file/inkscape-1.4.4_2026-05-05_dcaf3e7-x64.signed_xMx7DJV.msi
  - sha256: `2fa033e95113ae83d6430b2479e7e63e4266d0632a5b03f99ee3db9360e3b8b8`, 170323968 bytes.
  - Download it on the Mac into the shared folder with a command that can resume:
    `curl -fL --retry 3 --retry-delay 10 -C - -o ~/vmmate-recipe/inkscape.msi <URL>`. Before step 4, check that
    `stat -f %z ~/vmmate-recipe/inkscape.msi` prints 170323968; a smaller file means the download ended early
    (F15). VMMate checks the hash itself in step 4 (`sha256` on `install`); a mismatch is refused.
- The drawing: `python3 recipe-check-inkscape.py make-input --seed <N> --out ~/vmmate-recipe/drawing.svg`
  with a new N per run (any integer). It prints the file's sha256.

## The call sequence

`env` below is the id step 1 returns. Times are the ones we measured; "first run" means the
first Inkscape start in a new environment.

| # | MCP call | arguments | good result | time |
|---|---|---|---|---|
| 1 | `env_create` | `{"base": "win64-ref1-full"}` | `{"env": "<id>", ...}` with no `base_stale` | under 1 s (APFS clone) |
| 2 | (Mac) download + make-input | see Inputs | the MSI is 170323968 bytes and its sha256 matches (an early end: F15); drawing.svg written | download time |
| 3 | `share_list`, then `share_request` if needed | `{"kind": "source", "path": "/Users/<you>/vmmate-recipe", "reason": "Inkscape installer and a drawing for the recipe"}` | the folder is listed under `sources` (poll `share_list` after a request until it is) | the person's |
| 4 | `install` | `{"env": E, "path": "/Users/<you>/vmmate-recipe/inkscape.msi", "dest": "C:\\recipe\\inkscape.msi", "sha256": "2fa033e9...b8b8"}` | `dos_path` | about 1 s |
| 5 | `run` | `{"env": E, "exe": "C:\\windows\\system32\\msiexec.exe", "args": ["/i", "C:\\recipe\\inkscape.msi", "/qn", "/norestart", "ALLUSERS=1", "/l*v", "C:\\recipe\\msi.log"], "timeout_ms": 900000}` | `exit_code` 0 (3010 also means installed) | 8-29 s |
| 6 | `install` | `{"env": E, "path": "/Users/<you>/vmmate-recipe/drawing.svg", "dest": "C:\\recipe\\drawing.svg"}` | `dos_path` | under 1 s |
| 7 | `run` | `{"env": E, "exe": "C:\\Program Files\\Inkscape\\bin\\inkscape.com", "args": ["--export-type=png", "--export-area-page", "--export-dpi=96", "--export-background-opacity=0", "--export-png-color-mode=RGBA_8", "--export-filename=C:\\recipe\\drawing.png", "C:\\recipe\\drawing.svg"], "timeout_ms": 300000}` | `exit_code` 0 | 6.5-23.5 s (the first start in the environment) |
| 8 | `collect_artifacts` | `{"env": E, "paths": ["C:\\recipe\\drawing.png"], "wait_ms": 5000}` | `artifacts[0].saved` (a Mac path), `sha256`, no `missing` | under 1 s |
| 9 | (Mac) checker | `python3 recipe-check-inkscape.py check --svg ~/vmmate-recipe/drawing.svg --png <saved> --json verdict.json` | exit 0, `"ok": true` | about 1 s |
| 10 | `stop` | `{"env": E}` | `quiesced: true` | seconds |
| 11 | `env_destroy` | `{"env": E}` | done | seconds |

On any failure, call `run_log` `{"env": E, "lines": 80}` before `stop` and put it in the trace.
Inside the JSON arguments each Windows backslash is written twice (`C:\\recipe` is `C:\recipe`).

**Reuse (optional).** After step 5 succeeds once, `stop` and `base_snapshot`
`{"env": E, "name": "inkscape-1.4.4"}` keep the installed app as a base; later runs start at step 1
with `{"base": "inkscape-1.4.4"}` and skip steps 4 and 5. A base is per engine: after a VMMate
update, `env_create` may report `base_stale` (answer F2).

## What to return

The artifact (the PNG's Mac path and sha256) and this trace, as JSON:

```json
{
  "recipe": "docs/agents/recipe-v1.md inkscape-svg-to-png",
  "seed": 1234, "base": "win64-ref1-full", "env": "<id>", "app": "Inkscape 1.4.4",
  "calls": [{"tool": "env_create", "ms": 412, "ok": true}, {"tool": "run", "ms": 9000, "ok": false, "kind": "app_unresponsive", "message": "..."}],
  "runs": {"msiexec": {"exit_code": 0, "wall_ms": 0, "session": "cold", "stderr_tail": ""},
           "export": {"exit_code": 0, "wall_ms": 0, "session": "start", "stderr_tail": ""}},
  "artifact": {"saved": "/Users/.../drawing.png", "bytes": 0, "sha256": "..."},
  "verdict": {"ok": true, "checks": 0, "failures": []},
  "timings_s": {"install": 0, "export": 0, "base_to_artifact": 0},
  "run_log": null
}
```

`calls` lists every MCP call in order with its time and, for an error, its `kind` and message (an
agent that cannot time a call writes the duration the result reports, `wall_ms` of a `run` or
`timings_ms.total`, else `null`; `base_to_artifact` likewise: the sum of steps 1 and 4-8, or `null`);
`runs` keeps each `run` result's exit code, time, session and the end of its stderr; `run_log` is
the `run_log` result after a failure. scripts/e2e.py `agent-recipe` writes exactly this file
(recipe-trace.json) and the checker's verdict.json.

## Failure answers

| id | what you see | what to do |
|---|---|---|
| F1 | `env_create` error `not_found` for the base | the Windows base is not set up: `app_setup` `{"app": "windows"}` (minutes, once), then step 1 again |
| F2 | `env_create` result has `base_stale` | `base_refresh` `{"base": "win64-ref1-full", "name": "win64-ref1-full-r"}`, then step 1 with the new base; do not run the recipe in a stale environment (its first start runs a prefix update for minutes) |
| F3 | `install` error `needs_grant` | the folder is not shared: step 3 (`share_request`), wait until `share_list` lists it; never run `vmmate share` yourself |
| F4 | `install` error `policy_violation` naming the sha256 | the file is not the pinned installer (a damaged download or a new upload by the publisher): download again; if it still differs, stop and report it, never change the pin |
| F5 | step 7 fails at once (`not_found`, or `app_exited_early` within a second) | run the same arguments with `C:\Program Files\Inkscape\bin\inkscape.exe` (the GUI-subsystem binary; its console output may be empty) |
| F6 | step 5 `exit_code` other than 0 or 3010 | `collect_artifacts` `C:\recipe\msi.log` and return its last 50 lines; 1618 means another install still runs: `stop`, then step 5 once more |
| F7 | a `run` error `app_unresponsive` (timeout) | its `report.output` and `run_log` go into the trace; retry once with `timeout_ms` 600000 (a first start builds caches); a second timeout is a failure to report |
| F8 | step 8 lists the PNG under `missing` although step 7 returned 0 | Inkscape did not export: return step 7's `output` and `stderr` (an argument it did not accept shows there) and `run_log` |
| F9 | the checker says the size differs | the export flags changed (`--export-dpi=96 --export-area-page`); fix the call, not the checker |
| F10 | the checker says "no alpha" or "transparent expected" | the background was filled: keep `--export-background-opacity=0` and `--export-png-color-mode=RGBA_8`, and use a drawing from make-input (it sets no page colour) |
| F11 | the checker names wrong pixel colours | a rendering gap: return verdict.json and the PNG; do not retry with other flags |
| F12 | a result or error carries `crash` | return its first 40 lines and the record path it names; that is the diagnosis |
| F13 | an error `busy` | another call on that environment is still running: wait for its reply, then retry |
| F14 | step 7's result has an `imports` gap `arm64_only_dll` for `usp10.dll` ("loadable, not callable from x64") | a warning: the engine's usp10.dll is a plain arm64 build that Inkscape's libharfbuzz imports and the recipe never calls; go on with step 8. Only when step 7 failed, put the gaps in the trace |
| F15 | the download ends early: curl exits 18 (`transfer closed with N bytes remaining`) or 92 (`HTTP/2 stream ... was not closed cleanly`), or the file is smaller than 170323968 bytes | the publisher's download server cut the transfer; VMMate is not involved yet. Run the same `curl ... -C -` command again, up to three times a minute apart: it continues from the bytes already saved. If the file is still short, stop before step 4 and ask the person to put the MSI into the work folder themselves (from inkscape.org's Inkscape 1.4.4 Windows MSI download in their browser, or a copy they already have); step 4 checks the pin, so any copy with the right sha256 will do. Never fetch it from a third-party mirror and never change the pin. Report F15 with curl's exit code and the byte count you got |
