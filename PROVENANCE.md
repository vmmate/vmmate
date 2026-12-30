# Where the code comes from

VMMate is a mix of our own code and other people's. This page says which is which. The exact lists are in [NOTICE](NOTICE) (other people's work and licenses) and [docs/licensing/provenance.md](docs/licensing/provenance.md) (every Rust crate).

## Other people's work

- **Wine** gives Windows programs the functions they expect. We use version 11.0 from CodeWeavers' archive `crossover-sources-26.3.0`. It isn't stored here: the build downloads it. Wine belongs to its authors and is under the LGPL.
- **Ports of Wine code.** Some Rust crates translate or closely follow Wine source files. They keep Wine's license and name Wine's authors in their LICENSE files. Each crate's label in `Cargo.toml` names the Wine files.
- **Libraries** such as MoltenVK, FFmpeg, GnuTLS and FreeType, and Rust packages from crates.io.
- **ICU and Wine Mono,** both unchanged. ICU gives Windows programs functions for text and languages. Wine Mono runs programs that need .NET Framework. They are in the finished app, not in this repository: the packaging script downloads them.
- **Data:** the anti-cheat list comes from AreWeAntiCheatYet.

## VMMate's own work

Written with AI coding agents:

- the x86 translator, Direct3D on Metal, the Mac app, the sandbox and the MCP server
- most of the changes to Wine in `engine/patches*`. Some come from newer Wine versions or other published source; where we know that, the patch file says so. Each patch file shows exactly what changes, and [engine/CHANGES.md](engine/CHANGES.md) lists them.
- the parts of Wine we replaced without using its code

## How AI was used

AI agents, mostly Claude and some Gemini, wrote almost all of our own code. No person has read every line. [CONTRIBUTING.md](CONTRIBUTING.md#how-vmmate-is-made) says how we work.

Wine doesn't accept code written by language models. Please don't send our code to Wine.

## Why there is only one first commit

VMMate was built in a private repository. Its history has notes, test material and other companies' files that we can't publish. So this repository was made from a reviewed list of files, not from the old history.
