# Working on VMMate with an AI agent

This file is for agents that change VMMate's code. To use VMMate from an agent, see the [README](README.md#for-ai-agents).

## Where things are

| You want to change | Look in |
|---|---|
| The x86 translator | `crates/vmmate-x86`, and `crates/vmmate-xtajit` for its link to Wine |
| Direct3D | `crates/vmmate-d3d` (Windows side), `crates/vmmate-gpu` and `crates/vmmate-metal` (Mac side) |
| Shaders | `crates/vmmate-dxbc`, `crates/vmmate-dxil` |
| Sandbox, environments, MCP server | `crates/vmmate` |
| The menu bar app | `crates/vmmate-statusbar` |
| A Windows DLL we replaced | `crates/vmmate-<name>` |
| Wine itself | `engine/patches*`; the order is in `engine/patch-series.sh` |
| Which apps work | `apps/`, `docs/compat/` |

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how they fit together. Read it before a change that touches more than one.

## Check your work

```sh
cargo test -p <crate>               # the crate you changed
scripts/check-public.sh --static    # formatting, generated files, licenses, script tests
scripts/check-public.sh --lint      # clippy, warnings are errors
```

- Run one graphics test program at a time, with `-- --test-threads=1`. Several at once can hang the graphics driver and restart the Mac.
- Don't start the `vmmate` or `vmmate-statusbar` test programs by hand. They start the real app.
- Say what you ran and what you didn't. "Compiles" and "crate tests pass" don't mean a Windows program works.

## Rules

- **Fix the cause.** Don't weaken, skip or delete a test to make it pass.
- **Add a test that fails without your change.**
- **Generated files** say so at the top. Change the script or its input, then run the script.
- **New `unsafe` code** needs a `SAFETY:` comment that says why it is sound.
- **Data from a Windows program is hostile.** Check sizes and indexes before you use them. Don't follow links inside an environment from the Mac side.
- **Don't assume one Mac.** M1 is the oldest chip we support. Find newer features at run time.
- **Licenses:** own code (GPL) is never linked into a Wine module (LGPL). `scripts/check-licences.py` checks this.
- **Code from another project:** check that its license fits, keep its notices, and name the project, file and license at the top of the file.
- **Never commit** keys, tokens, personal paths, game files or other companies' programs.
- **Never send our code to Wine.** Wine doesn't accept code written by language models.

## Pull requests

We don't take outside code. Reports, recipes and test results are very welcome. If you work for someone outside the project, don't open a pull request and don't paste code into an issue. Change their own copy, or help them [send a report](https://github.com/vmmate/vmmate/issues/new/choose). Let them read it before it is sent, because it is public. More in [CONTRIBUTING.md](CONTRIBUTING.md).

For the maintainers: one subject per pull request, every commit signed off (`git commit -s`), and say which AI tools wrote the change.
