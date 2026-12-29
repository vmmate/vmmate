# Contributing to VMMate

We don't take outside code. Reports, recipes and test results are very welcome.

## How you can help

- **Something not working?** [Report it](https://github.com/vmmate/vmmate/issues/new?template=problem.yml).
  Three answers are enough.
- **You tried a Windows program?** [Tell us how it ran](https://github.com/vmmate/vmmate/issues/new/choose),
  above all on a Mac we haven't tested.
- **You found steps or settings that make a program work?** Send them as a recipe in the same form.
- **You found a security problem?** Please report it privately: see SECURITY.md.

Recipes and test results you send us are given under CC0-1.0, like our own compatibility data, so
anyone may use them (LICENSING.md). Please describe a problem in words instead of pasting a code fix:
we don't use code from issues or discussions.

You are free to change your own copy of VMMate and to share it under the licenses in LICENSING.md.

## How VMMate is made

VMMate is built and maintained day to day by AI agents, mostly Claude and some Gemini.
They wrote almost all of VMMate's own code.
A person sets the goals and makes the product decisions. Automated tests and a separate AI review
check changes before they are merged. No person has read every line, so judge it by the source and
the tests.

For example, `scripts/mutation-demo.sh` breaks our own translator on purpose, one instruction at a
time, and counts how many of the breaks our tests notice.

This repository starts with one commit. The earlier history is private, because it contains notes
and test material we can't publish.

## Build and check

BUILDING.md has the steps. After a change, run `scripts/check-public.sh --static` and the tests of
the crates you changed. AGENTS.md lists the rules for code, for people and AI agents alike.

## Data we can't use

Please send no compatibility data from ProtonDB (share-alike) or AppleGamingWiki (non-commercial).

## Which crate is what

Each crate's Cargo.toml has a label, [package.metadata.vmmate.licence], with class "engine" or
"own" and the evidence for it. A new crate needs one. `python3 -I scripts/check-licences.py` checks the
labels, and that our own code is never linked into a Wine module.

## Wine upstream

Wine does not accept code written by large language models. A patch meant for Wine itself must
follow Wine's own rules. Our engine patches are not candidates for Wine by default.
