# VMMate licences: which part is under which

VMMate is open-source software. Most of it is our own code under the GNU General Public
License, and the Windows engine is under the GNU Lesser General Public License, as Wine is.

| Part | Licence (SPDX) | Text |
|---|---|---|
| Our own code: the app, the x86 emulator, Direct3D on Metal, display, media, scripts and documents | GPL-3.0-or-later | LICENSE |
| The engine: Wine, our Wine patches and glue, and every crate linked into it | LGPL-2.1-or-later | licenses/vmmate/LGPL-2.1.txt |
| Compatibility data: the database, app profiles and recipes | CC0-1.0 | licenses/vmmate/CC0-1.0.txt |
| Code and data by others | each its own | NOTICE, licenses/ |

Copyright 2026 Oleg Kozynenko and the VMMate contributors. The licenses give no
warranty; their texts say so in full. Rights you have from buying VMMate, or by law, stay as they are.

## How to tell for one file

1. A licence line in the file (`SPDX-License-Identifier`) decides.
2. A file in `engine/patches*/` is LGPL-2.1-or-later, with or without such a line.
3. Otherwise its crate decides: the `license` field in the crate's Cargo.toml. Every crate also
   has a provenance label there, with the evidence for its class.
   docs/licensing/provenance.md lists them all.
4. Otherwise, if section 3 or NOTICE does not name it, it is our own code: GPL-3.0-or-later.

scripts/check-licences.py fails the build when a crate has no label, or a licence that disagrees
with it. The texts in licenses/vmmate/ are unmodified (sha256 in licenses/vmmate/SOURCES.tsv).

## 1. Our own code: GPL-3.0-or-later

You can redistribute it and/or modify it under the terms of the GNU General Public License as
published by the Free Software Foundation, either version 3 of the License, or (at your option)
any later version. In short, and only as a summary: you may use, study, change and share it, for
any purpose, paid or not. If you pass on a build or a changed version, pass on its source under
the same licence.

One crate of our own also holds code ported from Wine: `vmmate-fontmetrics`, with parts of Wine's
win32u and arithmetic from FreeType. Its LICENSE file names those authors.

## 2. The engine: LGPL-2.1-or-later

- Wine itself: the CodeWeavers LGPL source tree that the engine is built from. The build scripts
  fetch it; it is not stored here.
- Our Wine patches: everything in `engine/patches*/` is LGPL-2.1-or-later, whether or not the patch
  carries a licence line.
- The glue that is compiled into Wine modules, under `engine/` and `crates/vmmate-xtajit/pe/`: every
  such file has an LGPL licence line.
- Every crate of class `engine`: code ported from Wine, code linked into a Wine module, and code
  kept under the LGPL while its origin is in doubt. A crate that ports Wine code names Wine's
  authors in its LICENSE file.
- Twelve small libraries of our own that both the engine and the app link (basis `own-shared`).

Our GPL code is never linked into a Wine module. The engine loads it at run time as a separate
library. scripts/check-licences.py enforces that.

## 3. Compatibility data: CC0-1.0

The compatibility database, the per-app profiles and the recipes are dedicated to the public
domain. docs/licensing/recipes.md lists the files. The anti-cheat statuses come from
AreWeAntiCheatYet under the MIT licence, and that notice must stay with them
(licenses/areweanticheatyet/LICENSE).

The program that reads this data is our own code, under section 1. The app still checks the
signature of the data we deliver. The signature protects you from a changed file; it does not
limit what you may do with the data.

## 4. Source code for a build

Each public build has a source archive beside it, made by scripts/app-source.py from the exact
commit: all of our code, the build scripts, the vendored Rust crates, and the source of Wine,
FFmpeg, MoltenVK (engine/moltenvk-sources.tsv), the libraries in engine/deps-sources.tsv, and ICU
and Wine Mono (scripts/resource-parts.tsv). People who only want the LGPL engine can take the smaller archive that
scripts/engine-source-drop.sh makes.

Our signing keys are not part of the source. You can sign an engine you built yourself ad hoc, but it
then runs without one restricted Apple permission, the cross-architecture entitlement of the Wine
loader: 32-bit Windows programs do not run, and 64-bit x86 programs run more slowly.
engine/user-copy/README.txt has the steps for ad hoc signing, and only for that. To keep the
permission you need your own Apple developer account with that entitlement, and you sign the engine
yourself, without our script.

## 5. Name and logo

None of these licences covers the name "vmmate" or its logo: see TRADEMARK.md.

Contributions: CONTRIBUTING.md.
