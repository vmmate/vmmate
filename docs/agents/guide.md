# Use VMMate from your AI agent

VMMate runs Windows programs on an Apple silicon Mac without a virtual machine. Your agent can use it through MCP: it opens a program, sees its window, clicks and types, and reads the result.

## Connect

VMMate lists the agents it finds on your Mac and connects the one you choose:

```
/Applications/VMMate.app/Contents/MacOS/vmmate agents
/Applications/VMMate.app/Contents/MacOS/vmmate agents add claude-code
```

Names: `claude-code`, `codex`, `cursor`, `claude-desktop`, `antigravity`. For VS Code, use the command in the table below. Start a new session in your agent afterwards. `vmmate agents remove <name>` takes it out where the agent allows that. For VS Code, `vmmate agents remove vscode` tells you where to click.

By hand:

| Agent | Setup |
|---|---|
| Claude Code | `claude mcp add --scope user vmmate -- /Applications/VMMate.app/Contents/MacOS/vmmate mcp` |
| Codex | `codex mcp add vmmate -- /Applications/VMMate.app/Contents/MacOS/vmmate mcp` |
| VS Code | `"/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code" --add-mcp '{"name":"vmmate","command":"/Applications/VMMate.app/Contents/MacOS/vmmate","args":["mcp"]}'` |
| Cursor | in `~/.cursor/mcp.json`, the entry below |
| Claude Desktop | in `~/Library/Application Support/Claude/claude_desktop_config.json`, the entry below |

```json
{"mcpServers": {"vmmate": {"command": "/Applications/VMMate.app/Contents/MacOS/vmmate", "args": ["mcp"]}}}
```

## Let your agent hand programs in

Your agent copies a program into VMMate's `handin` folder, and may ask you first. Clicking Allow each time is enough. To stop the question, give this permission. Replace `/Users/you`. The folder is `~/.vmmate/handin`.

| Agent | Permission, and where |
|---|---|
| Claude Code | in `~/.claude/settings.json`: `{"permissions": {"additionalDirectories": ["/Users/you/.vmmate/handin", "/Users/you/Downloads"], "allow": ["Bash(cp *)"]}}` |
| Codex | in `~/.codex/config.toml`, under `[sandbox_workspace_write]`: `writable_roots = ["/Users/you/.vmmate/handin"]` |
| Cursor | in `~/.cursor/sandbox.json`: `{"additionalReadwritePaths": ["/Users/you/.vmmate/handin"]}` |
| VS Code | none needed: click Allow when it asks to run the copy |
| Antigravity | none needed: allow the copy when it asks |
| Claude Desktop | it can't copy files itself: put the program in the `handin` folder yourself |

- Add these to settings you already have, don't replace them.
- Claude Code needs the folder your programs are in as well, here Downloads. It can then read and copy files there without asking. Leave Downloads out if you don't want that.
- Unpacking a zip or deleting the copy afterwards may still ask.

## Ask

> Run ~/Downloads/tool.exe and tell me what it prints.

> Install the program in ~/Downloads/setup.exe, open it and describe its main window.

The first run prepares Windows, which usually takes a minute or two.

## What your agent can and can't do

- **Files.** It can't read your home folder through VMMate unless you share a folder. It hands a program in by copying it to VMMate's `handin` folder, or asks you to share one. Your agent may ask you before it copies.
- **Internet.** Off. If a program needs it, VMMate asks you, for that environment. Your answer is remembered. That covers every program in it, also ones added later. A store's servers (GOG, Epic and so on) need a yes too. You can allow the internet for all environments agents make in VMMate's Settings, never for your own.
- **Your own environments.** An agent can look at one you made. It can see, for example, its windows and pictures of them, the text in them, the list of installed programs, which Mac folders you share, and its logs, including the network log, which shows the servers its programs contacted. Looking never starts anything. It needs your yes before it starts, changes or deletes anything in it, or copies files out of it. If you say no, it can't do any of these. In environments the agent made itself, it doesn't ask.
- **Licenses.** Your agent accepts the license terms of programs you ask it to install. VMMate notes in its record of that run which program and page the agent accepted, with the text if it can read it, and that the agent did it for you. A silent install shows no license, and the record says so. A script the agent runs inside Windows can accept a license without VMMate noticing, so the record may not be complete. Agents are told to leave purchases, accounts, sign-in and activation to you, and to decline extra offers. These are instructions, not blocks.
- **VMMate's trial and license.** The 14-day trial starts with the first Windows program, also when your agent starts it. VMMate asks your agent to tell you. After the trial, VMMate starts no Windows programs until you enter a license key: in the VMMate menu, choose **Settings…**, then **Get License…**, then **Enter Key…**. Do this yourself and don't paste the key into the chat.
- **Not supported.** Online games with anti-cheat, and programs that need their own Windows driver. The agent is told when a check finds this.
- **Something not working?** [Report it](https://github.com/vmmate/vmmate/issues/new?template=problem.yml), and we look into it.

## Two things to know

- **Windows set up by an older VMMate.** VMMate now notes when an AI agent made a Windows setup, and won't use that one for your own apps by default. Setups from before this version have no such note, so VMMate trusts them. If an agent used VMMate on this Mac before you updated and you want to be sure, remove the old setup and run `vmmate setup windows` for a fresh one.
- **Programs you keep offline.** If you add a program to your always-offline list (`always-offline.json` in VMMate's data folder) while it is running with internet, it stays online until it starts again or its internet setting changes. Close the program first, then add it.

These rules cover agents connected through MCP. An agent that can also run commands in a terminal on your Mac acts as you there.
