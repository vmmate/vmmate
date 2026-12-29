Replacing a library in VMMate's Windows engine
==============================================

VMMate's Windows engine is Wine (LGPL-2.1-or-later) with third-party libraries. Several of them
are licensed under the GNU LGPL, version 3 or later: Nettle (libnettle, libhogweed), GMP
(libgmp), libidn2 and libunistring. The others are under LGPL 2.1 or later: GnuTLS, libtasn1,
gettext's libintl and Wine itself. You may replace any of these libraries with your own build
(modified or not). This file explains how. The licence texts are in this folder; the sources
are listed in the NOTICES file next to it, and corresponding source for public packages is
covered by the release source offer.

The engine shipped inside VMMate (/Applications/vmmate.app) is part of a signed, sealed bundle that
is not for in-place modification, so you cannot change files inside the app. Instead you make your
own copy of the engine, change the copy and tell VMMate to use it.

What your copy loses
--------------------
The shipped engine's program loader carries an Apple entitlement
(com.apple.developer.cross-architecture-support) that only a build signed by VMMate's developer
can have. Your copy is signed by you (ad hoc), so it does not have it. Your copy therefore:

  - has no hardware TSO: x86-64 programs still run, more slowly, with the emulator's software
    memory ordering (RCpc) instead of the processor's x86 ordering mode;
  - uses macOS's 16 KiB memory pages instead of the 4 KiB pages Windows programs expect
    (page-exact protections and write tracking are approximated);
  - cannot run 32-bit Windows programs at all. They need the
    low-4 GB memory layout, which requires the entitlement. A 32-bit program stops with
    "32-bit (WoW64) programs need the engine's loader signed with the cross-architecture
    entitlement".

Native arm64 and x86-64 Windows programs run normally. To go back, unset VMMATE_WINE_APP
(step 4); the shipped engine is never changed.

Steps
-----
1. Copy the engine out of the app (this keeps the app's own engine untouched):

     cp -R /Applications/vmmate.app/Contents/SharedSupport/engine ~/my-vmmate-engine
     xattr -dr com.apple.quarantine ~/my-vmmate-engine

   The second command removes the "downloaded from the internet" mark the copy inherits from the
   app. With the mark, macOS can refuse to run programs you signed yourself.

2. Put your library in place of the shipped one. The engine's libraries are in

     ~/my-vmmate-engine/Contents/Resources/wine/lib/wine/aarch64-unix/

   Keep the file name (for example libnettle.9.dylib; the numbers can differ, so use the names you
   see in that folder). Your build must be for arm64 (Apple silicon). Give it the same install name
   and the same references to the other bundled libraries as the file it replaces (otool -L shows
   them), for example:

     install_name_tool -id @rpath/libnettle.9.dylib libnettle.9.dylib
     install_name_tool -change /usr/local/lib/libgmp.10.dylib @loader_path/libgmp.10.dylib libhogweed.7.dylib

3. Re-sign the copy ad hoc. sign-engine.sh and engine-macho.py are in this folder (they are also
   in the engine source drop's scripts/):

     python3 --version          # any Python 3 (with the Command Line Tools you build with)
     cd /Applications/vmmate.app/Contents/Resources/licenses/replace-a-library
     bash sign-engine.sh ~/my-vmmate-engine

   This signs every program and library of the copy ad hoc, removes the loader's provisioning
   profile and turns off 4 KiB pages in the copy's settings (both need the entitlement), then
   checks every signature ("verified ... ad hoc, no entitlements"). The script signs ad hoc only; it
   refuses any other signing identity.

4. Use the copy. For agents and the command line:

     export VMMATE_WINE_APP=~/my-vmmate-engine
     /Applications/vmmate.app/Contents/MacOS/vmmate setup windows

   For the menu-bar app, quit VMMate first, then start it from a terminal with the same variable
   set (it runs the same setup when it starts):

     VMMATE_WINE_APP=~/my-vmmate-engine /Applications/vmmate.app/Contents/MacOS/vmmate-statusbar

   Windows environments made with one engine should be made again with the other.

The folder lib/wine/aarch64-carriers holds copies of the code of the Windows modules in
lib/wine/aarch64-windows (LGPL like them), which the shipped engine maps instead of copying that
code into each process. Your ad hoc copy does not use them, and a module you replace needs none:
a carrier that no longer matches its module is never used. You may delete the folder.

If a library you built does not load, the engine log of a run (in ~/.vmmate/runs/<run>/record/
engine.log) names the file and dyld's reason.

Replacing the font metrics helper
---------------------------------
The app's font metrics helper, Contents/MacOS/vmmate-fontmetrics, is GPL-3.0-or-later (the
crates/vmmate-fontmetrics crate, whose source is in the whole-app source archive, no longer in
the engine source drop). It is a separate program the app starts while it builds its font index,
so you can replace it without touching the app: build it from the whole-app source archive
(cargo build --release -p vmmate-fontmetrics) and set VMMATE_FONT_METRICS_HELPER to the absolute
path of your build, the same way as VMMATE_WINE_APP in step 4:

     export VMMATE_FONT_METRICS_HELPER=~/vmmate-source/target/release/vmmate-fontmetrics

A changed helper makes the app build its font index again at the next start. Unset the variable to
go back to the shipped helper.
