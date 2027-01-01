# The keyboard layout file, and keys in GTK programs

In GTK 3 and GTK 4 programs (Inkscape, GIMP, GnuCash and others) no shortcut with a letter or a number worked,
and their log said "Failed to translate keypress ... could not load the layout".

## Why

Windows keeps every keyboard layout in a DLL. `HKLM\SYSTEM\CurrentControlSet\Control\Keyboard Layouts\<id>` names it in
"Layout File", and its export `KbdLayerDescriptor` returns the layout's tables. GTK reads that file itself to turn a
key into a letter. Wine keeps one US table inside win32u and has neither files nor registry entries, so GTK finds
nothing and drops the key.

## The layout file

- `crates/vmmate-kbdus` is that DLL: Wine's US tables (LGPL-2.1-or-later) behind `KbdLayerDescriptor`, as an ARM64X
  file in system32 and an i386 one in syswow64. In both, pointers take 8 bytes: a 32-bit program on 64-bit Windows gets
  the tables in the system's form, and 32-bit GTK reads them so.
- Wine's list of modifiers is shortened to Shift, Ctrl and Ctrl+Shift. It also maps Alt+Shift onto the Shift column;
  GTK turns the list round, would find Alt+Shift there and give "a" for Shift+A.
- US is right for every Mac keyboard: win32u uses the same table for every language, so a key's virtual key and the
  file agree. Characters of the person's own layout reach the program as typed text.

## The registry entry

win32u lists the environment's own language and one more layout for each key under Keyboard Layouts. A full list of
languages would show up in every program's layout menu. So `crates/vmmate/src/kbdlayout.rs` writes one key, named after
the language Wine saved last (`HKCU\Control Panel\International`, `Locale`), and `HKCU\Keyboard Layout\Substitutes`
points every other language to it. After a change of the Mac's language the first start finds the tables through a
pointer (one extra layout shows until the next start). GTK follows these pointers since 3.24.34 at the latest; 3.24.31
does not and needs the key itself.

It is written while the environment is stopped: when it is made or reset, and at each cold start. A key or pointer
somebody else set stays, and then ours is left out. `VMMATE_KBDLAYOUT=0` takes the entry, the pointers and the files out.

## Prior art

| | how a program finds a layout's tables |
|---|---|
| Windows | a DLL per layout and its registry entry |
| Wine, X11 and Mac drivers | registry entries with a layout id, no file; GTK's shortcuts fail there too |
| ours | one file with the table win32u really uses |

A patch to win32u that fills the tables from the Mac's layout was the other way. It needs C code in Wine, and the
virtual keys would then differ from the ones the window process sends.

## Boundaries

None per frame. A GTK program opens two registry keys and loads one small DLL when it starts.

## Tests

- `vmmate-kbdus`: the tables read as GTK reads them, every ASCII character has a main key, one modifier combination per
  column, the same field offsets on every face (checked at compile time).
- `vmmate` `kbdlayout`: one key and the pointers, a change of language, off gives both hives back, other people's
  entries stay.
- On an engine: Ctrl+S, Ctrl+O, Ctrl+A and Alt+letter in Inkscape, GIMP (GTK 3) and a GTK 4 program; GnuCash
  (32-bit); the line "could not load the layout" is gone from their logs.
