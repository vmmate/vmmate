# Behaviour specification: the 8.3 names of Program Files in a Wine prefix

Specification, written on 11 Nov 2026 by an author who did not write the implementation.
This file describes behaviour only.

The part: in `crates/vmmate/src/apps/import.rs`, the two constants `PF_WINE_SHORT` and `X86_WINE_SHORT`
that `wow_path` uses, and the test helper `wine_short`, which is removed.

- SN-1. In a fresh prefix of a Wine engine, the 8.3 form of `C:\Program Files` is `PROG~FBU` and that of
  `C:\Program Files (x86)` is `PROG~5P2`. [OBS: probes/shortprobe, below]
- SN-2. The engine resolves these forms in any letter case (`C:\prog~fbu` resolves), and Windows' usual
  `C:\PROGRA~1` resolves to nothing. [OBS]
- SN-3. The controller holds the two names of SN-1 as constants (any letter case). It derives no 8.3 name
  from a long name, in code or in tests. [OWN]
- SN-4. When `wow_path` moves a 32-bit install's path from `C:\Program Files` to `C:\Program Files (x86)`,
  it treats `PROGRA~1` (any case) as a name of `C:\Program Files`, as well as the long name and SN-1's
  `PROG~FBU`, and writes the result with SN-1's `PROG~5P2` when the input used a short form. This is
  intended. Paths made on Windows (by an installer, or saved by the application there and carried into an
  imported bottle) can hold Windows' usual short name `PROGRA~1`, which resolves to nothing on the engine
  (SN-2). Rewriting it to a short name the engine resolves turns a dead path into the folder it meant, and
  the move to the `(x86)` folder is the one that `wow_path` makes for the long name anyway. Other
  Windows-style short names (`PROGRA~2`, or `~1` forms of other folders) are not rewritten, because nothing
  says which folder they name. [OWN]
- SN-4a. A name of `C:\Program Files` matches only as a whole path component. After `PROGRA~1` or
  `PROG~FBU` (any case) the component ends at the end of the string, a separator (`\` or `/`), a quote (`"`
  or `'`), a list separator (`;` or `,`), a NUL, or a space followed by anything, so `C:\PROGRA~1 /S` and
  `C:\PROGRA~1 x` are rewritten. The long name ends at the same characters except the space, and after a
  space only when what follows the spaces is nothing, a double quote, a switch (`/` or `-` followed by a
  character that is not white space: `/S`, `-q`) or a drive path (a letter and `:`). So
  `C:\Program Files /S` is rewritten, and `C:\Program Files x`, `C:\Program Files Foo\a.exe`,
  `C:\Program Files - Copy\app.exe`, `C:\Program Files 'x'`, `C:\Program Files -` and
  `C:\Program Filesx\A` stay unchanged. The long name is stricter because a folder can be named
  `Program Files <something>` while an 8.3 name cannot go on with a space; `(x86)` after a space is never
  a match, so a path that already names the `(x86)` folder stays as it is. A short form is replaced by
  SN-1's `PROG~5P2`; the long name keeps its own letter case and gains ` (x86)`. [OWN]
- SN-4b. The match applies only directly after the root of drive C: (`C:` in either letter case, then one
  `\` or `/`). `D:/Program Files/A`, `C:\x\Program Files\A` and `C:Program Files` stay unchanged. The match is
  not tied to the start of the string: every `C:` root in it is a candidate, so a URL
  (`file:///C:/Program Files/Acme/`), a later element of a NUL-separated list, a second path in a command
  line and a path after other text (`é C:\Program Files`) are rewritten. [OWN]
- SN-T1. A test checks the two constants against SN-1's table, ignoring case, and cites the probe record.
  The existing `wow_path` cases stay as they are; they include SN-4's `PROGRA~1` cases.
- SN-T2. `wow_path` cases for SN-4a. Present: `C:\PROGRA~1 /S`, `C:/PROGRA~1/A.EXE /S`, `C:\PROG~FBU`,
  `C:\Program Files /S`, `C:\Program Files -q`, `C:\Program Files ` (trailing space),
  `C:\Program Files C:\temp`, `C:\Program Files "x"`, `C:\Program Files\a` + NUL + `C:\Program Files` + NUL
  (rewritten); `C:\Program Files Foo\a.exe`, `C:/Program Files Foo`, `C:\Program Files - Copy\app.exe`,
  `C:\Program Files 'x'`, `C:\Program Files -`, `C:\Program Filesx\A`, `C:\Program Files (x86)\A`,
  `C:/Program Files (x86)/A`, `C:\PROGRA~2\A`, `C:\PROGRA~10\A`, `C:\Prog~5P2\A`, `C:\Prog~FBUX`
  (unchanged). To add: `C:\PROGRA~1 x` to `C:\Prog~5P2 x`; `C:\Program Files x` unchanged; `C:\PROGRA~1;C:\PROG~FBU,"C:\progra~1"` with all
  three short forms rewritten; `C:\PROGRA~1'` and `C:\PROGRA~1` + NUL rewritten; `C:\Program Files;D:\x`
  and `C:\Program Files,x` rewritten.
- SN-T3. `wow_path` cases for SN-4b. Present: `D:/Program Files/A`, `D:\Program Files\A`,
  `C:\x\Program Files\A`, `C:Program Files` (unchanged); `c:\prog~fbu\acme`, `C:/Program Files/Acme/a.exe`,
  `C:\Program Files/Acme`, `file:///C:/Program Files/Acme/`, `é C:\Program Files`, a quoted command line with
  two paths (rewritten). To add: `D:\PROGRA~1\A`, `C:\x\PROGRA~1\A`, `C:PROGRA~1\A` (unchanged);
  `c:/program files/a` to `c:/program files (x86)/a` (rewritten).

## Probe record

`docs/specs/probes/shortprobe/run.sh <wine> <wineserver>` boots a throwaway prefix and runs `probe.bat`,
which prints each folder's short form through `cmd`'s `%~s` modifier and tests `PROGRA~1` and a lower-case
short form with `if exist`. Wine's `cmd` prints the last path component in its long form, so the names are
read from paths one level below the folder (`Common Files`).

Run 1 (11 Nov 2026, this machine, `wine-9.0 (Ubuntu 9.0~repack-4build3)`):

    pf C:\Program Files
    pf86 C:\Program Files (x86)
    common C:\PROG~FBU\Common Files
    common86 C:\PROG~5P2\Common Files
    progra1 none
    lower-case-short resolves

**R-SN-ENGINE.** The Mac operator runs the same script with the reference engine's `wine` and
`wineserver` (`scripts/nocrash.sh` first).

Run 2 (12 Nov 2026, R-SN-ENGINE, by the Mac operator): the reference engine ref1 r47 (`wine-11.0`,
vmmate-engine.json db0dff5d1fe8), through `scripts/nocrash.sh`. The six lines are identical to run 1,
so SN-1 and SN-2 are [OBS] on the reference engine as well. SN-4's premises hold there too: `PROGRA~1`
names nothing, and `PROG~5P2`, the name SN-4 writes, names the `(x86)` folder in any letter case. SN-3,
SN-4a and SN-4b describe the controller only and do not depend on the engine.
