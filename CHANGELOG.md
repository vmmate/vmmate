# Changes

Each release gets a section here, newest first. The format follows [Keep a Changelog](https://keepachangelog.com/).

## 1.0.1 (January 2027)

Repairs for problems in 1.0.0.

- **Letter shortcuts:** programs made with GTK 3 or GTK 4, such as Inkscape, GIMP and GnuCash, ignored shortcuts with letters, such as Ctrl+S. VMMate now gives them the keyboard file they were missing.
- **Google Chrome and Microsoft Edge** crashed when their window opened maximized. They now open normally.
- **Open** brings back a minimized window. It also starts a program again once its window has closed, even if the program needs a few seconds to end.
- **Installing** no longer ends early when Windows is still installing a part while the new program is already open.
- **Missing pictures:** we repaired two causes. One could hide the tool buttons in Tux Paint, the other the color wheel in Paint.NET. Paint.NET still stops responding when you draw with the brush.
- **Internet off:** when the internet is switched off for a program, VMMate waits up to three seconds until its open connections are cut.
- **Free space:** VMMate checks for as much free space as setup needs, and says plainly when there isn't enough.
- **Updates from 1.0.1 on:** VMMate's own idle parts no longer stop an update. If an update fails while no Windows app is open and no AI agent is connected, the earlier version comes back without a wait of about five minutes. If the update to 1.0.1 itself stops with "The update wasn't installed", try once more.
- **List of tested programs, corrected:** Paint.NET is now listed as "Problem found". Rows of programs tested only on a hidden screen now say so.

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
