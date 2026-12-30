# Changes

Each release gets a section here, newest first. The format follows [Keep a Changelog](https://keepachangelog.com/).

## 1.0.0 (December 2026)

The first public version.

- Runs 64-bit and 32-bit Windows programs on Apple silicon Macs with macOS 27 or later.
- Direct3D 8, 9, 11 and 12 on Metal. Vulkan through MoltenVK.
- A menu bar app that installs, starts and removes Windows programs.
- Opens .exe and .msi files from the Finder, and asks before it runs one for the first time. When VMMate is ready for the first time, it asks macOS to open both kinds of files with it. If another app has them, macOS may ask you first.
- A sandbox for Windows programs.
- A built-in MCP server for AI agents.
- A 14-day trial. After that, the ready-made app needs a license key, which your Mac checks itself.

Known problems are in the [README](README.md#known-issues).
