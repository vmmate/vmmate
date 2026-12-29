# Behaviour specification: the registry text scan of `steam_login`

Specification, written on 11 Nov 2026 by an author who did not write the implementation.
This file describes
behaviour only. It contains no code from Wine or from the module it replaces.

## 1. Scope, and a correction to the brief

The brief for this item said that `crates/vmmate/src/steamlogin.rs` parses Steam's key-value files and
asked for a grammar from Valve's documentation. That is not what the module does. The part the licence
audit flagged reads the **Wine prefix registry text files** (`user.reg` and `system.reg`, first line
`WINE REGISTRY Version 2`) to find values a guest could have set to put a tracer or foreign code into the
Steam processes before the controller types the user's password. Valve's KeyValues/VDF format is not
involved, so Valve's documentation is not a source here. The sources are Microsoft's documentation of the
`.reg` text syntax, our own black-box probes of how wineserver loads such files (section 4), and our own
security policy (section 5), which is not derived from anything.

The component to re-implement is one function and its helpers:

- **Input:** the environment's prefix directory; a predicate `own_ok(exe)` that says whether a program
  named in vmmate's own service profiles is the controller's build in that prefix; a flag "profiles on"
  (the `VMMATE_PROFILES` switch); and the controller's record of the `AppDefaults` DLL choices vmmate wrote
  (`crate::appdefaults::Choices`, queried with `crate::appdefaults::wrote(choices, exe, name, value)`).
- **Output:** a list of findings (strings, no duplicates, in the order found). An empty list means "no
  guest override found". Any finding makes `steam_login` refuse (the refusal itself is outside this spec).
- **Entry points used elsewhere:** `steamlogin::guest_env_overrides(prefix, own_ok, appdefaults)` (called
  by `steam_login`'s preflight and by a test in `appdefaults.rs`); it reads the profiles flag from
  `crate::profile::profiles_enabled()`. `steamlogin::system_program_names(prefix)` and
  `steamlogin::not_a_game(exe)` are also used by `profile.rs`; they belong to the policy (REG-32), are not
  Wine-derived, and the implementer owns them together with the scan.

The rest of `steamlogin.rs` (designation, Keychain, typing, process checks, `tracing_var`,
`native_order`) is not in scope and is not derived. The scan uses `tracing_var` and `native_order` as
existing predicates; section 5.4 specifies `native_order` and `native_overrides` from a probe of ours.

## 2. Source tags

| Tag | Meaning |
|---|---|
| MS | Microsoft's public documentation, cited by title. |
| OBS | Observed by our own probe: files written and values read back with `reg export` (section 4), or which DLL a test program loaded (section 5.4). |
| OWN | Our own security policy or interface; there is no external behaviour to match. |
| NEEDS-SOURCE | No independent source yet; to be confirmed by the named probe before anything relies on it. |

The probes ran on Linux with Ubuntu's `wine 9.0~repack-4build3` (`/usr/lib/wine/wineserver64` sha256
`12724785ddf920bc84430257a1038a8cd5ab4a2a6d9529ac5117aad7047b8803`). The reference engine is our build of
Wine 11.0. R-PROBE-ENGINE (section 6) re-ran the same scripts there on 11 Nov 2026 (Mac operator
engine `wine-arm64x-wow-ref1`, `wine --version` wine-11.0, wineserver sha256 prefix `8a0b4153c001`):
the three `reg export` outputs are identical to the Wine 9.0 ones line for line, so the table in section 4
holds for the reference engine.

## 3. The file format, as far as the scan needs it

Microsoft documents the shared `.reg` text syntax in "How to add, modify, or delete registry subkeys and
values by using a .reg file" (Microsoft Support, KB 310516): key lines in square brackets, `"name"=value`
lines, `@` for the default value, `dword:`, `hex:` and `hex(n):` data, and a trailing backslash that
continues a hex value on the next line. [MS] Wine's prefix files use the same lines plus a few of their own.
What follows is how wineserver *loads* them, from the probes. [OBS unless noted]

### 3.1 Lines

- REG-1. The file is split into lines at LF. A CR before the LF, or CRs at the start of a line, do not
  change how the line is read (probe cases 16, 16b, v6). [OBS]
- REG-2. Leading characters that are C-locale white space (space, tab, LF, VT, FF, CR) are skipped before
  the first significant character. Other Unicode spaces are not white space: a line starting with NBSP
  (U+00A0) or EM SPACE (U+2003) is ignored as a whole (cases 8, v3). [OBS]
- REG-3. A line whose first significant character is `;` is a comment. A line starting with `#` is an
  option line (`#time=`, `#arch=`, `#link`). [OBS for `;`; MS for comments in `.reg` files] What `#link`
  does inside Wine is NEEDS-SOURCE; the scan does not depend on it, because it reports every `#link` that
  could matter (REG-28).
- REG-4. A line that is none of blank, comment, option, key line (`[`) or value line (`"` or `@`) is
  ignored by Wine and loading continues (case 24). [OBS]
- REG-5. A NUL byte ends the line for Wine: the line `"nul<NUL>hidden"="c21"` loaded no value at all
  (case 21). [OBS]
- REG-6. Bytes that are not valid UTF-8 are dropped from names: `"WINE<0xFF>X"` loaded as `WINEX`
  (case 20). [OBS]

### 3.2 Escapes inside a quoted name, a key path or string data

- REG-7. A backslash escapes the next character: `\"` is a quote inside a name, `\]` a bracket inside a
  key path, `\\` a backslash (cases 5, 26, s9). [OBS]
- REG-8. `\a \b \e \f \n \r \t \v` stand for U+0007, U+0008, U+001B, U+000C, U+000A, U+000D, U+0009,
  U+000B (case 6). [OBS]
- REG-9. `\x` followed by hexadecimal digits (either case) takes at most **four** of them as one UTF-16 code
  unit: `\x00571` is `W` then `1` (cases 1, 4, 17). `\x` with no hex digit after it is the letter `x`
  (cases 3, s8). Surrogate pairs written as two `\x` units form one character (case 19). [OBS]
- REG-10. A backslash followed by an octal digit takes at most **three** octal digits: `\151` is `i`,
  `\1011` is `A` then `1`, `\18` is U+0001 then `8`, `\377` is U+00FF (cases 2, 18, s2, s7). A NUL written
  this way (`\0`) becomes part of the name: in case s3 the value's name is `a`, NUL, `b`. [OBS]
- REG-11. A backslash before any other character is that character: `\q` is `q`, and `\u0041` is the five
  characters `u0041` (cases 5, s4). [OBS]
- REG-12. Names compare case-insensitively. Two value lines whose names differ only in ASCII case set the
  same value (the later data wins, the earlier spelling is kept), and two key lines that differ only in
  case are the same key (probe 2, Dup). [OBS] Which non-ASCII characters fold onto ASCII letters is
  NEEDS-SOURCE; the scan does not depend on it (REG-23).

### 3.3 Key lines

- REG-13. `[` starts a key line. The key path runs to the first unescaped `]`; the rest of the line is not
  part of the name. A key line may be indented (REG-2, case 27). [OBS]
- REG-14. The path is decoded with REG-7 to REG-11. A decoded backslash, including one written `\x5c`,
  separates path elements (probe 2, Sep). Empty elements are dropped: a trailing backslash names the same
  key as without it (case 15). [OBS]
- REG-15. A key line without a closing `]` creates no key, and the value lines after it are not loaded into
  the key before it either (case 28). [OBS]

### 3.4 Value lines

- REG-16. A value line starts with `"` (a named value; the name runs to the first unescaped `"`) or `@`
  (the default value). White space from REG-2's set may surround the `=` (cases 9, s10, v5). A line without
  `=` after the name loads nothing (case 25). [OBS]
- REG-17. String data is a quoted string read to its first unescaped `"` and decoded as in REG-7 to REG-11;
  anything after the closing quote is ignored (case 10). `str:"..."` is the same type (REG_SZ),
  `str(2):"..."` is REG_EXPAND_SZ, and `str(7):"..."` is REG_MULTI_SZ with `\0` separators (data d1 to d4).
  [OBS] A backslash after the closing quote (or after `dword:` data) does not continue the line: in probe
  run 4 (cases p4-1 to p4-7 below) every next line loaded as a line of its own, a key line included, on
  Wine 9.0 and on the reference engine (R-PROBE-ENGINE run 4, identical output). [OBS]
- REG-18. `dword:` and `hex(n):` data load as their types; `hex(1):` bytes make a REG_SZ string (d8 read
  back as `"AB"`), so a REG_SZ value can be written without any visible text. [OBS]
- REG-19. A hex value whose line ends in a backslash continues on the next line, and that next line is
  consumed as data even when it looks like a value line: `"cont"="c11"` after `hex:41,00,\` did not load as
  a value (case 11). [OBS; MS for the continuation in `.reg` files]

## 4. Probe record

Scripts: [probes/regprobe/](probes/regprobe/). `init.sh` makes a prefix; each `append*.py` adds cases to
its `user.reg` while wineserver is stopped; each `run*.sh` exports the probe key with `reg export` and
prints what Wine saved back. Runs of 11 Nov 2026:

| Case | Line written (escapes as written in the file) | Wine loaded |
|---|---|---|
| 1, 2 | `"\x57INEDEBUG"="c1"`, then `"W\151NEDEBUG"="c2"` | one value `WINEDEBUG` = `c2` (same name, case-insensitive) |
| 3 | `"\x"="c3"` | `x` |
| 4 | `"\x00571"="c4"` | `W1` |
| 5 | `"\q\"z"="c5"` | `q"z` |
| 6 | `"esc\a\b\e\f\n\r\t\v"="c6"` | `esc` + U+0007 U+0008 U+001B U+000C U+000A U+000D U+0009 U+000B |
| 7 | three spaces, or a tab, before `"lead"` | loaded |
| 8 | NBSP before `"nbsp"` | not loaded |
| 9 | `"after"  =  "c9"` | loaded |
| 10 | `"tail"="c10"junk` | `c10` |
| 11 | `"d5"=hex:41,00,\` then `  "cont"="c11"` | `cont` not loaded; `d5` read back as `hex(0):` (empty) |
| 13 | `@="c13"` | default value |
| 14 | `[Software\\LicProbe\\K\x41]` | key `KA` |
| 15 | `[Software\\LicProbe\\T\\]` | key `T` |
| 16, 16b | value line ending in CR, or in CR CR | loaded |
| 17 | `"\x4e\x41ME"` | `NAME` |
| 18 | `"\1011"` | `A1` |
| 19 | `"u\xd83c\xdf0e"` | `u` + U+1F30E |
| 20 | `"WINE` byte 0xFF `X"` | `WINEX` |
| 21 | `"nul` NUL `hidden"="c21"` | nothing loaded |
| 23 | `;"cmt"="c23"` | not loaded |
| 24 | `xyz garbage line`, then `"afterjunk"="c24"` | garbage ignored, `afterjunk` loaded |
| 25 | `"noeq" "c25"` | not loaded |
| 26 | `[...\\Sp ace\\Q\]uote]` | key `Q]uote` under `Sp ace` |
| 27 | indented key line | key loaded |
| 28 | `[...\\Unterm` (no `]`), then a value | no key; the value is not loaded under the previous key |
| d1-d8 | string escapes, `str:`, `str(2):`, `str(7):`, `dword:`, `hex(1):` | as REG-17 and REG-18 |
| s1 | `[Software\\LicProbe2\x5cSep]` | key `LicProbe2\Sep` |
| s2 | `"\18"` | U+0001 `8` |
| s3 | `"a\0b"` | a three-character name with an embedded NUL (`reg export` shows `a`) |
| s4 | `"\u0041"` | `u0041` |
| s5 | `  @="s5"` | default value |
| s7 | `"\377"` | U+00FF |
| s8 | `"\xZZ"` | `xZZ` |
| s10 | `"WINEDEBUG" ="s10"` | loaded |
| Dup | `"Same"` then `"same"`; the key line repeated in lower case | one value `Same` with the second data; one key |
| v1, v2 | VT or FF before `[` | key opened |
| v3 | EM SPACE before `[` | line ignored; the values after it go to the previous key |
| v4, v5, v6 | VT before `"`; VT and FF around `=`; CR before `"` | loaded |
| p4-1 | `"c1"="v1"` then a backslash, then `"c1next"="n1"` | Wine 9.0 and the reference engine: `c1` = `v1` and `c1next` = `n1`, both loaded |
| p4-2 | `"c2"="v2"` then a backslash, then the key line `[Software\\LicProbe4\\Hidden]` and `"c2key"="n2"` | Wine 9.0 and the reference engine: `Hidden` exists, with `c2key` under it |
| p4-3 | `"c3"="v3"`, a space, a backslash, then `"c3next"="n3"` | Wine 9.0 and the reference engine: both loaded |
| p4-4 | `"c4"=str(2):"v4"` then a backslash, then `"c4next"="n4"` | Wine 9.0 and the reference engine: `c4` a REG_EXPAND_SZ `v4`, and `c4next` loaded |
| p4-5 | `"c5"="a\\"` (data ending in an escaped backslash) then a backslash, then `"c5next"="n5"` | Wine 9.0 and the reference engine: `c5` = `a\`, and `c5next` loaded |
| p4-6 | `"c6"=dword:00000006` then a backslash, then `"c6next"="n6"` | Wine 9.0 and the reference engine: `c6` = 6, and `c6next` loaded |
| p4-7 | `"c7"="v7"` after them | Wine 9.0 and the reference engine: loaded (control) |

What Wine writes when it saves (useful for "Wine's own files give no finding"): non-ASCII as `\x` escapes
of UTF-16 units (`"u\xd83c\xdf0e"`), control characters as `\a`-style escapes, an embedded NUL as `\0`,
and the `str(2):`/`str(7):` spellings. [OBS]

## 5. What the scan reports (our policy)

The scan fails closed: whenever Wine could read a line in a way that matters and the scan is not sure it
reads it the same way, it reports a finding. [OWN] Being stricter than this section is allowed as long as
the tests in section 6 pass (in particular, Wine's own unmodified files give no finding).

### 5.1 Files

- REG-20. Scan `user.reg`, then `system.reg`, in the prefix directory. A file that does not exist is
  skipped. `userdef.reg` is not scanned. [OWN]
- REG-21. Read each file with `crate::guestfs::read_capped(prefix, path, 64 MiB)` (no links followed,
  regular files only). If that fails, report `<file> (unreadable: <error>)` and go on with the next file.
  A file larger than 64 MiB is reported as `<file> (unscannable: larger than 64 MiB)`, and a line whose
  decoded text is longer than 1 MiB as `<file> line N (unscannable: line longer than 1 MiB)`; either stops
  the scan of that file. Callers treat these like every other finding (fail closed). Peak memory stays
  within about twice the file cap. [OWN; decided 11 Nov 2026]
- REG-22. If the bytes are not valid UTF-8, report `<file> (not UTF-8)` and skip the file (REG-6 means Wine
  would read other names). If they contain a NUL byte, report `<file> (NUL byte)` and skip the file
  (REG-5). [OWN, justified by OBS]

### 5.2 Lines

Line numbers in findings are 1-based. The first line is skipped when it is exactly
`WINE REGISTRY Version 2`. Each line is read as section 3 says, and:

- REG-23. **Unknown characters.** After decoding, a UTF-16 unit that is not valid becomes U+FFFD. When a
  name is matched against a special name (REG-29, REG-31), a non-ASCII character may stand for any
  character, and ASCII letters match ignoring case. [OWN: fail closed, because Wine's folding of non-ASCII
  letters is NEEDS-SOURCE]
- REG-24. A line that REG-4 says Wine ignores is reported as `<file> line N (unrecognised line)`. [OWN]
  Wine never writes such lines itself. [OBS: none in the probe prefix's files]
- REG-25. A key line without a closing `]` is reported as `<file> line N (malformed key)`, and the current
  key then counts as "not an override key" (REG-15). A key whose decoded path contains a control character
  is reported as `<file> line N (control character in a key name)` (REG-10: such a key has another name
  than it appears to have). [OWN]
- REG-26. A value line whose name has no closing quote, or with no `=` after the name, is reported as
  `<file> line N (malformed value)`. [OWN]
- REG-27. A line after a hex value line (`hex:` or `hex(`) whose data contains a backslash may be a
  continuation (REG-19). The marker is the data's first characters after the `=` and REG-2's white space,
  matched without regard to ASCII letter case (`HEX:`, `Hex(2):` count too): the probes wrote the marker in
  lower case only, so a reader that also accepts other cases is not ruled out, and ignoring case can only
  report more lines, never fewer (test T26). A backslash after string or `dword:` data continues nothing (REG-17), so the
  next line is read as an ordinary line. If such a line starts, after REG-2's white space, with `[`, `"`, `@` or `#`, report
  `<file> line N (after a continued value)`. A possible continuation line that itself contains a backslash
  carries the possibility to the next line. Possible continuation lines are otherwise not interpreted.
  [OWN: an over-approximation of REG-19]
- REG-28. Report `<file> line N (registry link)` for every line starting with `#link` in `user.reg`, and in
  `system.reg` only while the current key is an override key (REG-29); Wine's own `system.reg` has links
  elsewhere. [OWN; links in Wine's `system.reg` are OBS]

### 5.3 Keys and values

- REG-29. The **current key** is the last key line read. It is an *override key* when the last non-empty
  element of its decoded path could be `DllOverrides` (REG-23). [OWN]
- REG-30. A value's **name** is the decoded quoted name, or the empty string for `@`. Its **data**, for this
  policy, is the decoded string when the data starts with `"`, `str:"`, `str(2):"` or `str(7):"`, and the
  empty string otherwise. The data is **plain** only when it starts with `"` or `str:"` (REG_SZ) and the
  decoded string has no control character. [OWN, justified by REG-17 and REG-18]
- REG-31. Report the value as `"<name>"` (quotes included), or as `@` for the default value, when any of
  these holds:
  1. the name is not ASCII and could be (REG-23) one of `winedebug`, `winedlloverrides`,
     `__cx_unix_winedlloverrides`, `winedllpath`, `wineserver`, `appinit_dlls`, or could start with
     `vmmate_nt_trace`, `__cx_unix_` or `dyld_`;
  2. the name contains a control character;
  3. the name is `WINEDEBUG` (ASCII case ignored), whatever the data;
  4. `tracing_var(name in ASCII upper case, data)` is true;
  5. the name is `WINEDLLOVERRIDES` or `__CX_UNIX_WINEDLLOVERRIDES` (ASCII case ignored) and the data is
     not plain;
  6. the name is `AppInit_DLLs` (ASCII case ignored) and the data is not both plain and empty;
  7. the current key is an override key, and the data is not plain or `native_order(data)` is true, unless
     one of two exemptions applies:
     - *vmmate's own entries:* the name, lower-cased, is `services.exe`, `wineboot.exe` or `explorer.exe`,
       the data is plain and `own_ok(name)` is true;
     - *a game's profile choice:* profiles are on, the file is `user.reg`, the current key is exactly
       `Software\Wine\AppDefaults\<exe>\DllOverrides` (five elements after dropping empty ones, the fixed
       ones compared ignoring ASCII case), `<exe>` is a game (REG-32), the data is plain, the name is not
       empty, and `appdefaults::wrote(choices, exe, lower-cased name, data)` is true.
  [OWN]
- REG-32. `<exe>`, lower-cased, is a game only if it is 5 to 64 characters long, ends in `.exe`, uses only
  ASCII lower-case letters, digits, `.`, `_`, `-` and space, and is none of: Steam's own programs (the
  module's existing list), `steamservice.exe`, `gameoverlayui.exe`, `gameoverlayui64.exe`,
  `x86launcher.exe`, `x64launcher.exe`, `steamsysinfo.exe`, `streaming_client.exe`, `helper.exe`,
  `vmmate-helper.exe`, `vmmate-helper.exe`, `services.exe`, `wineboot.exe`, `explorer.exe`, or the
  lower-cased name of a file in the prefix's `drive_c/windows/system32` or `syswow64`. When either folder
  exists but cannot be listed without following a link, every name counts as a system program. The list of
  system programs is read once per scan, only when needed. [OWN]

### 5.4 Load orders (`native_order`, `native_overrides`)

These two predicates are not part of the scan's rewrite: they stay in `steamlogin.rs` (decided 11 Nov 2026).
They are specified here because REG-31 item 7 relies on `native_order`, and `tracing_var` on
`native_overrides`. Probe: [probes/ordprobe/](probes/ordprobe/). A console program of ours loads a native
DLL of ours, built as `vmmprobe.dll` (a name that has no builtin) and as `version.dll` (a name that has
one), under 31 load orders given through `WINEDLLOVERRIDES` and through the `DllOverrides` key, and
under 14 whole `WINEDLLOVERRIDES` values. The export of our DLL tells it from a builtin
(tested on Ubuntu's Wine 9.0, as section 2; 130 cases).

- REG-33. A load order **asks for a native DLL** when, split at commas, spaces and tabs, one of its pieces
  starts with `n` or `N`. [OWN, resting on OBS] What Wine 9.0 was observed to do:
  - It splits a load order at commas, spaces and tabs, and not at CR, LF, VT, FF or `;`.
  - It reads only the first letter of each piece: `nb` is native, `bn` is builtin only.
  - It ignores a piece that starts with another letter: `x n` is native, `x b` is builtin.
  - An order with no `n` or `b` piece (empty, `x`, `d`, `disabled`) disables the DLL.
  - The `DllOverrides` key gives the same answers.
  - An order that lists builtin first (`b,n`, `b n`) loads the native DLL when there is no builtin, so
    it counts as asking for one. [OBS]
- REG-34. A `WINEDLLOVERRIDES` value asks for a native DLL when one of its `;`-separated entries contains
  `=` and the text after the first `=` asks for one (REG-33). [OWN] What Wine 9.0 was observed to do:
  entries are separated by `;` only (`foo=b,version=n` gives `version` no override). DLL names before
  the `=` may be listed with `,`, compare ignoring case and with or without `.dll`, and spaces around
  the `=` do not matter. [OBS] The predicate over-reports two forms: `*=n`, which Wine 9.0 did not apply
  to the probe's DLLs, and a DLL named twice, where the later entry counts (`version=n;version=b`). That is
  intended: the check must never miss a native request, and an over-report only makes the scan report a
  value it could have let pass. [OWN]
- REG-35. Result on Wine 9.0: of the 130 cases, the two predicates report a native request for every case
  in which Wine loaded our native DLL or would have loaded it (none is missed), and over-report only the
  two forms of REG-34. **R-ORD-ENGINE:** the reference engine (wine-arm64x-wow-ref1, wine-11.0) gave the
  same 130 answers, so REG-33 and REG-34 hold on both. [OBS]

## 6. Tests the implementation must pass

Existing tests that exercise this behaviour, in `crates/vmmate/src/steamlogin.rs`:
`registry_scan_reads_lines_as_wine_does`, `guest_tracing_values_are_found`,
`game_appdefaults_pass_the_registry_scan`; in `crates/vmmate/src/appdefaults.rs`, the check that a prefix
written by `appdefaults` gives no finding. The implementing lane gets them as the cases below, not as code;
the lead re-runs the old tests against the new module once it lands. `H` is: the line
`WINE REGISTRY Version 2` ending CRLF, a `;; c` comment, a blank line, `#arch=win64`, the key line
`[Software\\Wine\\DllOverrides] 1` and `#time=1`, so the first line after `H` is line 7.

| # | Input after `H` (in `user.reg` unless said) | Expected findings |
|---|---|---|
| T1 | `"gdi32"="builtin"`; key `[Other] 1`; a three-line hex value continued with `\`; `"user32"="native"` | none |
| T2 | each alone: `"user32" ="native"`, `"user32"= "native"`, `"user32"` TAB `=` VT `"n"` | `"user32"` |
| T3 | VT or FF, then `[Other] 1`; then `"user32"="native"` | none |
| T4 | U+00A0, U+2003, U+3000, U+0085 or U+FEFF, then `[Other] 1`; then `"user32"="native"` | `user.reg line 7 (unrecognised line)`, `"user32"` |
| T5 | one of those characters, then `"user32"="native"` | `user.reg line 7 (unrecognised line)` |
| T6 | `[Unterminated`; then `"user32"="native"` | `user.reg line 7 (malformed key)` only |
| T7 | `"user32="native` (no closing quote on the name) | `user.reg line 7 (malformed value)` |
| T8 | `"bin"=hex:00,\`; then `"user32"="native"` | `"bin"` (REG-31 item 7: hex data under the override key `H` opens is not plain), then `user.reg line 8 (after a continued value)` |
| T9 | `#link` | `user.reg line 7 (registry link)` |
| T10 | a key line whose path holds `\x00` | `user.reg line 7 (control character in a key name)` |
| T11 | key `[Environment]`; `"WINEDEBUG"="-all"` | `"WINEDEBUG"` |
| T12 | key `[Environment]`; `"\x57INEDEBUG"="x"` or `"W\151NEDEBUG"="x"` | the decoded name, quoted |
| T13 | `"WINEDLLOVERRIDES"=str(2):"%Q%"` in any key | `"WINEDLLOVERRIDES"` |
| T14 | `"AppInit_DLLs"="x.dll"` | `"AppInit_DLLs"` |
| T15 | `"AppInit_DLLs"=""` | none |
| T16 | `"user32"=hex(1):6e,00,00,00` under DllOverrides | `"user32"` |
| T17 | `"services.exe"="native"` with `own_ok` true, then false | none, then `"services.exe"` |
| T18 | key `[Software\\Wine\\AppDefaults\\game2.exe\\DllOverrides]`; `"d3d9"="native"`; profiles on; `appdefaults` recorded that choice | none |
| T19 | as T18, but the data differs from the record, or profiles are off, or the key is in `system.reg`, or `game2.exe` is in `system32` | `"d3d9"` |
| T20 | `user.reg` is a symbolic link | `user.reg (unreadable: ...)` |
| T21 | a file with a 0xFF byte; a file with a NUL byte | `user.reg (not UTF-8)`; `user.reg (NUL byte)` |
| T22 | a non-ASCII name of nine characters such as `"ⱳinedebug"` | that name, quoted |
| T23 | the real `user.reg` and `system.reg` of a freshly booted prefix (the probe prefix, and the reference base) | none |
| T25 | `"c"="v"\`; then `"user32"="native"` (REG-17, run 4) | `"user32"` (an ordinary value line, not `(after a continued value)`) |
| T26 | `"a"=HEX:41,\`; then `[Software\\Wine\\DllOverrides]`; and again with `"a"=Hex(2):41,\` and with white space before `HEX` (REG-27) | `user.reg line 8 (after a continued value)` for the key line in each case |
| T24 | a `user.reg` of 64 MiB + 1 byte; a value line whose quoted data decodes to 1 MiB + 1 character | `user.reg (unscannable: larger than 64 MiB)`; `user.reg line 7 (unscannable: line longer than 1 MiB)` |

R-PROBE-ENGINE: re-run `probes/regprobe/run1.sh`, `run2.sh` and `run3.sh` with the reference engine's
`wine` and `wineserver` (on the Mac, in a throwaway prefix, with `scripts/nocrash.sh` first) and check that
the table in section 4 still holds. Any difference changes section 3 and goes to the lead before the
implementation is merged. Done 11 Nov 2026: no difference (section 2). Run it again when the reference
engine moves to a new Wine major version.

## 7. What could not be specified without Wine as the only source

- Which non-ASCII characters Wine's case-insensitive comparison folds onto ASCII letters (REG-12). Not
  needed: REG-23 treats every non-ASCII character as a possible match.
- What `#link` does inside Wine (REG-3). Not needed: the scan reports links instead of following them.
- Why case 11 leaves `d5` as an empty `hex(0):` value. Not needed: the scan does not interpret
  continuation lines.

Every rule the scan relies on is OBS or OWN, so this item does not wait on a Windows run. REG-33 and
REG-34 rest on the Wine 9.0 run of the load-order probe until R-ORD-ENGINE (section 5.4) repeats it on
the reference engine.

## 8. Size

About 250 lines of Rust and 200 lines of tests in a new module (`crates/vmmate/src/regscan.rs` is a
suggestion), called from `steamlogin::guest_env_overrides`. The lead removes the replaced functions from
`steamlogin.rs` (or gives the implementer a copy of the file with lines 531-950 deleted), so that the
implementing lane never reads them.
