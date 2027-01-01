# What the shipped app owes under the LGPL

This is our reading of the GNU LGPL 2.1 (licenses/vmmate/LGPL-2.1.txt) for vmmate.app as packaged by
scripts/package.sh. It is not legal advice; unsettled points are stated plainly below. Since 23 December 2026 our own
code is GPL-3.0-or-later (LICENSING.md), so the app as a whole owes its complete source as well:
scripts/app-source.py makes that archive. The engine-only drop below stays for people who want just
the LGPL parts.

## What in the app is LGPL

- Wine (CodeWeavers crossover-sources-26.3.0) with our patches, in Contents/SharedSupport (the
  engine): its unix .so modules, its PE DLLs, wineserver and the loader (engine/notices.tsv lists
  every Mach-O with its licence).
- Our engine-class crates (docs/licensing/provenance.md): linked into ntdll.so and wineserver
  (vmmate-nt, vmmate-ntmem, vmmate-server and the own-shared kernels they link), into
  winevulkan (vmmate-vkrec) and ntdll.dll (vmmate-rtlsync), and our PE DLLs that replace Wine's
  (vmmate-crt and its faces, vmmate-dsound, vmmate-gdi32, vmmate-wic, vmmate-xinput,
  vmmate-bcrypt, the C2Rust ports, ...) plus the unix modules vmmate-gdi, vmmate-audio and
  vmmate-dnsapi.
- The engine's shared-code carriers, lib/wine/aarch64-carriers/<module>.vmmcar (OPT-LAUNCH,
  docs/designs/opt-launch-shared-image.md): signed Mach-O copies of the code sections of the PE
  modules in lib/wine/aarch64-windows, so derived from that LGPL object code. vmmate-carrier
  (own-shared, LGPL-2.1-or-later) writes them from the modules; NOTICES and
  engine/notices.tsv list them, and the drop's README says how to write them again. A replaced or
  rebuilt module needs no carrier: the loader uses one only when it matches the module byte for
  byte, else it copies the module's code as before, so carriers never stand in the way of relinking.
- Third-party LGPL libraries: the FFmpeg subset, the GnuTLS closure, gettext's libintl (NOTICE).

Our own code (the controller, the emulator, the display core, Direct3D, media; GPL-3.0-or-later) is a
"work that uses the Library" (section 5): it reaches the engine only across dynamic boundaries
(libvmmate_display.dylib loaded by winemagic.so, libvmmate_media.dylib loaded by vmmmedia.so and
winedmo.so, the emulator loading vmmate_ndll_wine.so, the controller starting Wine processes).
scripts/check-licences.py enforces that no own-class crate is linked statically into LGPL code.

## Section 6: what we owe each user who gets the app

1. **Source of the Library (6a or 6c).** The complete corresponding source of every LGPL part we
   ship, with our changes, in machine-readable form: either accompanying the app or through a
   written offer valid for at least three years. scripts/engine-source-drop.sh builds the drop
   (Wine tarball, patches, glue, build scripts, the engine crates). Proposal: publish the drop next
   to every release on the website, put the written offer in the About box and in
   Resources/licenses, and keep every drop for three years.
2. **Every engine-class crate is in the drop (LIC3, 2026-11-11).** The drop takes its crate list
   from the provenance labels (scripts/check-licences.py --crate-classes, class engine: 34 crates
   on 2026-11-11), with each crate's tracked files and LICENSE, and
   one offline cargo workspace with the dependencies vendored. --verify checks the drop against
   the labels (every engine crate present, none labelled own) and --self-test checks that rule on a
   scratch tree. The drop also carries the scripts that build those crates' modules (LIC3 review
   M3): scripts/build-module.py with its table scripts/rust-modules.tsv (which scripts/package.sh
   reads too), scripts/arm64ec-link.sh, scripts/arm64ec-bridges.py,
   scripts/build-engine-services.sh (vmmate-svchost and vmmate-desktop, called by
   scripts/package.sh) and scripts/build-audio.sh, each ours
   (an SPDX line "LGPL-2.1-or-later"), and .cargo/config.toml
   with the release's linkers and rustflags after the vendoring config. --verify fails when one of
   them is missing. Two test targets include files outside the engine set (vmmate-server's hivefile
   test reads vmmate-offreg's test hive; vmmate-pe, which held the other, is no longer an engine
   crate), so they do not build from the drop.
3. **The right to modify and to debug (section 6, first paragraph).** The terms under which we
   distribute the app must "permit modification of the work for the customer's own use and reverse
   engineering for debugging such modifications". GPL-3.0 allows both, so the source
   licence is fine; any other terms shipped with a build must not forbid reverse engineering of the app for that purpose.
4. **Notices (section 6 and 6's last paragraph).** Prominent notice that the app uses the LGPL
   libraries and the LGPL text: Resources/licenses and Resources/NOTICES already carry them
   (scripts/package.sh); the About box points to them.
5. **A way to use a modified Library (6b).** Every LGPL part is a separate shared object (a .so,
   .dylib or PE DLL) that the app loads at run time, and the code linked statically into ntdll.so
   and wineserver is LGPL in full, so a user can rebuild any of them from the drop and put the
   result in place of ours. scripts/package.sh writes Resources/licenses/replace-a-library/ with
   the steps (decision D4).

## Replacing a library under the hardened runtime

The app is signed with Apple's hardened runtime and notarised, and
the native arm64 Wine loader needs a restricted entitlement with a provisioning profile. Under the
hardened runtime, library validation refuses to load a library that is not signed by Apple or by
our own team. So a library a user rebuilt does not load from inside the app.

The way we offer is a copy of the engine outside the app. `replace-a-library/README.txt` (from
engine/user-copy) gives the steps: copy the engine out of the bundle, put the rebuilt library in the
copy, sign the copy ad hoc with the `sign-engine.sh` beside the README, and point the app at it with
`VMMATE_WINE_APP`. The app itself stays unchanged. The copy has no provisioning profile, so it lacks
the restricted entitlement. The README says what that costs: no hardware TSO, 16 KiB pages, and no
32-bit Windows programs. The README and its script cover ad hoc signing only. A user whose own Apple
developer account has that entitlement can sign the copy with it, but has to do so by hand.

Our reading: the LGPL 2.1 (unlike GPL-3/LGPL-3) has no "installation information" clause, so it
requires that the user be able to use a modified library with the work, not that our signature
accept it. Whether the copy is enough, given what it loses, is not settled here. The alternative
is to let the app load libraries we did not sign
(com.apple.security.cs.disable-library-validation), which would weaken its protection against
injected code.

Since 2026-12-23 our own code is GPL-3.0-or-later, which does include an installation-information
rule (section 6). That rule covers code passed on together with a device. We do not sell Macs, so
we read it as not applying to the app.

## Build scripts and module installation

Section 0 of the LGPL 2.1 counts "the scripts used to control compilation and installation of the
library" as part of its complete source code. The engine source drop carries our module build
scripts (`scripts/build-module.py`, `scripts/rust-modules.tsv`, `scripts/arm64ec-link.sh`,
`scripts/arm64ec-bridges.py`, `scripts/build-engine-services.sh`, `scripts/build-audio.sh`) under
`LGPL-2.1-or-later` (item 2 above). The controller's module installer (`crates/vmmate/src/rustmods.rs` and `comcompat.rs`,
which copy the module sets into an environment's `system32` and `syswow64`) is published under
`GPL-3.0-or-later` in the whole-app source archive (`scripts/app-source.py`).

## Checklist before a release that ships the engine

- [ ] The source drop holds every engine-class crate (item 2 above: done by the labels) and passes --verify --trusted-build on the Mac.
- [ ] The drop and the written offer are on the website for the release, kept three years.
- [ ] Resources/licenses holds the LGPL text, Wine's LICENSE and AUTHORS, and NOTICES.
- [ ] replace-a-library/README.txt works as written with this release's engine.
- [ ] The end-user terms allow modification and reverse engineering for debugging the LGPL parts.
