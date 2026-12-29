# Behaviour specification: the controller's host font face cache and font index

Specification, written on 11 Nov 2026 by an author who did not write the implementation.
This file describes
behaviour and our own file formats. It contains no code from Wine, from FreeType or from the modules it
replaces (`crates/vmmate/src/hostfaces.rs`, `crates/vmmate/src/fontindex.rs`).

## 1. What the component is

The controller (crate `vmmate`) prepares two read-only files that every GUI process of an environment
maps, so that win32u does not parse the Mac's ~290 font files and the engine's data fonts in every process:

| File | Made by | Consumer (our LGPL engine glue) | Environment variable | Purpose |
|---|---|---|---|---|
| face cache (magic `VMMFACE1`) | `hostfaces::current(home)` | engine patch 0018 (win32u) | `VMMATE_FONT_FACES` | per host font file: the faces win32u's own OpenType reader would take, each as a small sfnt for that reader to parse |
| font index (magic `VMMFIDX1`) | `fontindex::current(home, wine_root)` | engine patch 0041 (win32u) | `VMMATE_FONT_INDEX` | per data and host font file: the faces win32u adds, in order, and per face the metrics that `EnumFontFamiliesExW` reports |

The caller is `runtime.rs` (around line 1700): it adds each path to the run's environment and to the
sandbox profile's read-only list, unless `VMMATE_FONT_FACES=0` / `VMMATE_FONT_INDEX=0` is set in the
controller's environment (A/B switches; not in scope). Public API the replacement must keep (our own
interface): `hostfaces::{current, ENV}`, `fontindex::{current, ENV}`; `hostfaces::{build, valid, MAGIC,
MAX_CACHE}` and `fontindex::{build, valid, MAGIC, VERSION, MAX_INDEX, METRICS_SIZE}` are used by tests and
probes. Inputs the replacement uses as they are: `crate::hostfonts::{current, list, fingerprint}` (the host
font list, NUL-separated absolute paths), `crate::policy::{SYSTEM_READ, real_path}`.

## 2. Source tags

| Tag | Meaning |
|---|---|
| OT | The OpenType specification (Microsoft Typography, learn.microsoft.com/typography/opentype/spec), by table. |
| MS | Microsoft's Win32 documentation, by page title. |
| FT-DOC | FreeType's public API reference (freetype.org/freetype2/docs/reference), by function. |
| APPLE | Apple's TrueType Reference Manual (developer.apple.com/fonts/TrueType-Reference-Manual), by table. |
| OWN | Our own format, interface or design choice; nothing external to match. |
| PROBE | Decided by an engine probe that compares the answers with and without our file (section 8). The probe observes behaviour; nobody reads Wine to pass it. |
| NEEDS-SOURCE | The only source we know is Wine's implementation (or FreeType's internals). Not restated here. Must be established by the named probe, by the golden corpus of section 7.3, or be left to win32u. |

## 3. Invariants

- FONT-INV-1 (equality). For every process, every answer of `EnumFontFamiliesExW`, `GetTextMetricsW`,
  `GetOutlineTextMetricsW`, `GetTextFaceW` and `GetTextCharsetInfo` that `tests/engine/fontenum.c` and
  `tests/engine/faces.c` record is byte-identical with the file and without it (64-bit and WoW64
  processes). [OWN requirement, PROBE]
- FONT-INV-2 (fallback). Any file may be written as "in-process" (win32u parses it itself, as without our
  files), and any index face may carry "no metrics" (win32u realizes it as before). Both are always
  correct; they only cost speed. Whenever the implementation is unsure of a rule, it uses them. [OWN]
- FONT-INV-3 (trust). Both files are made by the controller from host files and engine files only; nothing
  is read back from an environment. Parsing is bounded: every offset and length is checked against the
  file before use, with 64-bit arithmetic (an offset plus a length that wraps 32 bits is out of bounds).
  A malformed or hostile font file can make its own entry "in-process" but cannot crash the controller,
  read outside its mapping or loop forever. [OWN]
- FONT-INV-4 (coverage and speed). On the acceptance Mac, at least 80 % of the host font files get faces in
  the face cache (the existing test `parses_the_hosts_fonts` asserts this). The probe's `bench` mode
  (first, second and third `EnumFontFamiliesExW` with no name and `DEFAULT_CHARSET`, then `ANSI_CHARSET`,
  one family, `CreateFont` + `GetTextMetrics`) must not be slower with the new files than with today's.
  [OWN]
- FONT-INV-5 (size and speed budget). Checked by section 9 step 4 of
  [font-metrics-helper.md](font-metrics-helper.md) on the acceptance Mac (the host fonts, the
  reference engine), against that section's build A:
  1. The payloads of the index's type 1 entries (the blobs of section 5.3) total at most 768 bytes per
     type 1 face on average. (Build A, 12 Nov 2026: 0.44 MB for 677 faces, about 650 bytes.)
  2. The index file is at most 1.15 times the size of build A's and at most 768 KiB. (Build A: 0.55 MB.)
  3. In the `bench` mode, medians of 10 rounds run alternately in one session (A, B, S, A, B, S, ...), and
     each enumeration's time compared only as a ratio within that session:
     a. the second and third enumerations with build B's index take at most 1.05 times their time with build
        A's index;
     b. the first enumeration with build S's index takes at most 1.05 times its time with build A's index, and
        the first enumeration with build B's index takes at most CAP-F longer than with build S's.
     Build S's index is build B's with one change: each file that is kind 0 in B only because FONT-6 item 5
     refuses one of its faces, and kind 1 in A, gets A's record for it. B - S is then the cost of the faces
     that FONT-6 item 5 leaves to win32u: win32u parses them at a process's first enumeration, once per
     process, and they change no answer (FONT-INV-1, FONT-INV-2). CAP-F bounds that cost per process: CAP-F
     = [to fill from the splice bench after 15:00 on 12 Nov 2026; at most 2.0 ms, the lead's suggestion].
     The S index is a measuring aid for this item only: it is built for the bench, never shipped, and no rule
     is written from its records. When FONT-7a relaxes FONT-6 item 5 for a table kind, that kind's files
     leave S's change, and when it relaxes all three, item b reads as item a.
  The 5 % covers the spread of a median of 10 rounds; it is not room for a slower design. Absolute times are
  not compared across sessions: build A's first enumeration measured 4.48 ms in acceptance
  (06:44 on 12 Nov 2026, against the 1.70 MB index of an earlier build B) and 2.90 ms at 12:15 the same day,
  with the same engine, index file and script but a different load and a different other arm, and the two
  causes cannot be separated. [OWN; the numbers are the spec author's. Evidence for item b, acceptance A of
  12 Nov 2026 (integ-unit3 5be22c808): B/A 1.578 for the first enumeration (A 2.90 ms, B 4.58 ms)
  and 0.97 for the second and third; with B's index the engine opened 90 font files at the first
  enumeration against 75 with A's, and the 15 extra are among the 17 files that are kind 1 in A and kind 0
  in B because of FONT-6 item 5 (`sbix`, `bdat` or `bloc`, `fvar`): Pilgiche.ttf, Monaco.ttf, Geneva.ttf,
  AppleLiGothic-Medium.ttf, PingFangUI.ttc, Cochin.ttc, AppleLiSung-Light.ttf, STIXTwoText.ttf,
  HeadlineA.ttf, Osaka.ttf, PCmyoungjo.ttf, KefaIII.ttf, OsakaMono.ttf, Skia.ttf, STIXTwoText-Italic.ttf,
  NotoSansSyriac-Regular.ttf and Apple Color Emoji.ttc; the splice bench's result: to fill]

## 4. File formats (ours)

All integers little-endian. "Pad to 4" appends zero bytes until the length is a multiple of 4. These
layouts are the interface with engine patches 0018 and 0041 and must be reproduced exactly. [OWN]

### 4.1 Face cache, `VMMFACE1`

1. Header, 16 bytes: the 8 ASCII bytes `VMMFACE1`; u32 total file length; u32 file record count.
2. One file record per non-empty entry of the host font list, in list order:
   u32 record length (from the start of this record, a multiple of 4); u32 kind (0 = in-process, 1 =
   faces); u32 face count (0 when kind is 0); u32 path length in bytes without the NUL; the path bytes as
   listed (absolute, so the first byte is `/`), a NUL, pad to 4; then per face: u32 sfnt blob length,
   u32 the number of faces the file declares (1, or the collection's font count), the blob, pad to 4.
3. Cap: 32 MiB. A cache that would be larger is not written (no cache for that font set).

A reader accepts the file only if: the length is between 16 bytes and the cap; the magic matches; the total
equals the file length; each record's length is a multiple of 4 and ends inside the file; kind is 0 or 1;
kind 0 has 0 faces; at most 256 faces; the path is NUL-terminated inside the record and starts with `/`;
the face entries end exactly at the record's end; the records end exactly at the file's end.
`hostfaces::valid` implements this check, and `current` reuses an existing file only when it passes.

### 4.2 Font index, `VMMFIDX1`

1. Header, 64 bytes: `VMMFIDX1`; then ten u32 words: total length, format version (1), offset of the data
   font directory path, data file count, offset of the first data file record, host file count, offset of
   the first host file record, metrics record count, offset of the metrics array, metrics record size (80);
   then 16 zero bytes.
2. At the path offset (64): the real (canonical) path of the engine's data font directory
   (`<wine_root>/share/wine/fonts`), NUL-terminated, pad to 4. Empty (just the NUL) when there is none.
3. Data file records, then host file records. A record: u32 record length (multiple of 4, from its start);
   u32 kind (0 in-process, 1 faces); u32 face count (0 for kind 0, at most 256); u32 name length; the name,
   a NUL, pad to 4; then per face an entry: u32 entry length (a multiple of 4, at least 20); u32 face type
   (1 = sfnt blob, 2 and 3: see section 6); u32 the number of faces the file declares; u32 metrics index
   (0xFFFFFFFF = no metrics); u32 payload length; the payload; pad to 4. Data file names are bare file
   names; host file names are the absolute paths from the host list.
4. The metrics array: one 80-byte record per face that has metrics, in the order the faces were written.
5. Cap: 48 MiB. An index that would be larger is not written. The size check may also count the index
   side's own blob copies of faces that the helper then answers itself (type 3), so an index just under the
   cap can be refused; that is allowed. [OWN; decided 11 Nov
   2026]

The data files are every directory entry of the data font directory that is a regular file after
following links, sorted by the bytes of the name. The host files are the non-empty entries of the host
list in list order. [OWN]

The 80-byte metrics record follows the field order of Microsoft's `NEWTEXTMETRICW` (MS: "NEWTEXTMETRICW
structure"), without `ntmFlags` (the consumer takes it from the face), with the four character fields
widened to u16, and with two words of ours at the end:

| Bytes | Fields |
|---|---|
| 0-43 | i32 each: tmHeight, tmAscent, tmDescent, tmInternalLeading, tmExternalLeading, tmAveCharWidth, tmMaxCharWidth, tmWeight, tmOverhang, tmDigitizedAspectX, tmDigitizedAspectY |
| 44-51 | u16 each: tmFirstChar, tmLastChar, tmDefaultChar, tmBreakChar |
| 52-59 | u8 each: tmItalic, tmUnderlined, tmStruckOut, tmPitchAndFamily, tmCharSet; 3 zero bytes |
| 60-79 | u32 each: ntmSizeEM, ntmCellHeight, ntmAvgWidth, flags, code page word |

`flags` (ours, read by patch 0041): bit value 1 = the last character depends on the process's locale
(a symbol font); 2 = the face is an sfnt (the consumer adds TMPF_TRUETYPE or TMPF_DEVICE from the face's
own ntmFlags); 4 = the face is scalable; 8 = the code page word is valid and replaces an empty code page
signature (fsCsb[0]). `tmCharSet` is 0 for sfnt faces (types 1 and 3), and the consumer fills in the
enumerated charset; for a type 2 face (a Windows FNT face) it is the charset byte of the FNT header (MS:
"Windows 3.0 Font File Format", `dfCharSet`), which the consumer uses as is. The index side copies the 80
bytes it gets from the helper and never computes or checks this field. [OWN]

A reader accepts the index only if: the length is between 64 bytes and the cap; the magic, total length,
version 1 and metrics size 80 match; the path offset is at least 64 and below the data records' offset,
with a NUL between them; the metrics count times 80 equals the bytes from the metrics offset to the end;
every record and entry is laid out as above, ends inside its parent and the entries fill their record
exactly; a face type is 1, 2 or 3; a metrics index is 0xFFFFFFFF or below the metrics count; the data
records end exactly at the host records' offset and the host records exactly at the metrics offset.
(Patch 0041 additionally runs win32u's reader over every type 1 blob.)

### 4.3 Where the files live, and when they are rebuilt

- The face cache is `<home>/cache/font-faces/<16 hex digits>-<n>.faces`, where the digits are a 64-bit
  fingerprint (below). The index is `<home>/cache/font-index/<engine>-<16 hex digits>-<n>.index`, or
  `<engine>-<16 hex digits>-<n>-degraded.index` for an index written degraded (font-metrics-helper.md
  CACHE-3). **Engine key:** `<engine>` is 16 lower-case hex digits of a 64-bit hash of the format tag
  (below) followed by the bytes of the canonical path of the engine's data font directory (nothing when
  there is none), so every engine's index files carry its key in their names and the pruner reads it from
  the name alone, never from the file's contents. The fingerprint digits are as below for both files,
  and `<n>` is a number of ours.
  and `<n>` a number of ours. The replacement must use values of `<n>` (or fingerprint inputs) that no file
  written by the old implementation can have, so that old files are never reused. [OWN] Recorded choice of
  the controller lane: `<n>` is 1 for both files. **Format tag:** the 22 ASCII
  bytes `vmmate-clean-room-fc-1` are the first input of both fingerprints (the face cache's and the index's),
  hashed before every other input, so no file written by the old code can have a matching name. A test
  cites this rule as "section 4.3, format tag": for the same other inputs, a fingerprint computed
  without the tag differs from one computed with it. The index's fingerprint also covers the helper
  (font-metrics-helper.md CACHE-2).
- Write to `.<name without its extension>-<pid>.tmp` in the same directory, then rename into place; on a failed rename remove
  the temporary file and report no file. An existing file is reused only when it passes the reader check.
  The result is cached in memory per fingerprint and dropped when the file has vanished. [OWN]
- The face cache's fingerprint is the host font fingerprint: `hostfonts::fingerprint()`'s inputs (the font
  directories' times) and, as well, the size and modification time of every file under those roots (every
  file, not only font files), read with `stat` only (no file is opened), so that a font rewritten in place
  changes it. [OWN; decided 11 Nov 2026] The index's fingerprint must change whenever
  any of these changes: the format version, a revision number of ours that is bumped whenever the same
  inputs could give different contents, the host font fingerprint, the data directory's path, and each
  data directory entry's name, inode, size and modification time (seconds and nanoseconds). Any good
  64-bit hash of those inputs serves. [OWN]
- Files are parsed in parallel (up to 8 worker threads, never more than the number of files), and the
  results are written in input order. [OWN]
- No input may make the code panic. Both build profiles use `panic = "abort"`, so a panic ends the
  controller and cannot be caught; vmmate-fontidx and vmmate-regscan both deny the lints that allow a
  panic (the same set in both crates). FT-E11 and the fuzz cases check it. [OWN; decided 11 Nov 2026]
- **Launch budget.** On a launch, building the face cache and the index together gets at most 5 seconds
  of wall time. If the build is not complete by then, this launch goes on as if there were no index and
  no face cache, but the build is not abandoned. It continues off the launch path, in a low-priority
  background thread of the controller process that started it, with the helper's limits (IDX-6)
  unchanged, and stores the complete file when it finishes, so the next launch finds it. Nothing
  incomplete is ever stored as a complete file.
  - One build runs at a time per home (the existing `BUILDING` guard). The guard never makes a launch
    wait: a launch that finds a build in progress goes on without an index.
  - If the controller process exits before the build finishes, nothing is stored, and the next launch
    starts the build again.
  - A build that fails is degraded and retried in a later UTC hour (font-metrics-helper.md CACHE-3).
  - If the budget runs out while the face cache is still being built, the background build may store the
    face cache only; the index is then built on the next launch, under that launch's budget.
  - A build that runs out of file descriptors (EMFILE or ENFILE on an open, a pipe or a process start)
    stores nothing, neither the face cache nor the index, and the next launch tries again. No file is made
    in-process under FONT-1 for that reason.
  [OWN; decided 11 Nov 2026, amended the same day]
- **Pruning.** A cache directory serves several engines, and a running environment may still use an
  older file, so pruning keeps files by engine and by age. After a file is written successfully, the
  controller prunes that file's directory (`font-faces` or `font-index`), reading each entry with
  `lstat` (modification time, file type) and its name, never its contents:
  1. Groups: in `font-index`, the files whose names have the form of the first point of this section,
     grouped by their engine key; in `font-faces`, every `.faces` file of that form, as one group (the
     face cache does not depend on the engine).
  2. In each group, keep the newest complete file and the newest degraded file (by modification time).
  3. Delete any other file of a group, and any other regular file in the directory whose name has neither
     form (for example a file of the old implementation), when its modification time is more than 7 days
     old.
  4. Delete `.*.tmp` files whose modification time is more than one hour old.
  5. If more than 64 files (other than `.tmp` files) remain, delete files that step 2 does not keep and
     step 6 does not protect, oldest first, until 64 remain.
  6. Never delete a file modified in the last 24 hours (step 4 aside), the file just written, a directory,
     or anything outside the directory; a link is removed as a link (step 3 or 5) and never followed.
  [OWN; decided 11 Nov 2026, replacing the earlier "current file plus three" rule after the
  controller review. The engine key in the file name is the author's choice.]

## 5. Which faces get a blob, and what the blob holds

### 5.1 File-level rules

- FONT-1. Leave a file in-process when: it cannot be opened, is not a regular file, is empty or is larger
  than 256 MiB; or, for host files, its canonical path is not under one of `policy::SYSTEM_READ` (the
  sandbox could not open it, so win32u's own failure must happen as before). [OWN]
- FONT-2. Read only the parts of the file the rules need (the CJK collections are tens of MB), either
  through a read-only private mapping or with positioned reads (`pread`). Positioned reads are preferred:
  a file truncated while it is read then gives a short read (the file is in-process) instead of a SIGBUS.
  [OWN; decided 11 Nov 2026]
- FONT-3. The first four bytes decide the container (OT: "Font file" and "Font collections"): `ttcf` is a
  collection (font count, u32 at offset 8; table directory offsets, u32 each from offset 12); 0x00010000 or
  `OTTO` is a single face. Anything else (WOFF, Apple `true` or `typ1` fonts, PostScript, NE/MZ `.fon`
  files, data forks) is in-process in this level. [OT; OWN for the choice]
- FONT-4. A collection with a font count of 0 or above 256 is in-process. [OWN]
- FONT-5. If any face of a file is not accepted by FONT-6, the whole file is in-process (a file's record
  lists all its faces or none). [OWN]

### 5.2 Face-level rules (conservative)

- FONT-6. A face is accepted only when all of these hold, else FONT-5 applies:
  1. its table directory (12 bytes plus 16 per table, OT "Table directory") lies inside the file;
  2. every table record's offset plus length, computed without overflow, lies inside the file, no length is
     0, and no tag occurs twice;
  3. `head` exists and is at least 54 bytes (OT `head`: the table's defined size), `hhea` at least 36
     bytes (OT `hhea`), `OS/2` at least 86 bytes (OT `OS/2`: the size of version 1; version 0 fonts, 78
     bytes, stay in-process here), and `name` at least 6 bytes;
  4. `name` has format 0 or 1, its record array (12 bytes per record after the 6-byte header) lies inside
     the table, and every record's string (storage offset plus string offset, plus length) lies inside the
     table (OT `name`);
  5. none of these tables is present: `EBLC`, `EBDT`, `EBSC`, `CBLC`, `CBDT`, `sbix` (OT: embedded and
     colour bitmap tables), `bloc`, `bdat`, `bhed` (APPLE: bitmap tables), `CFF2`, `fvar` (OT: variable
     fonts). How GDI enumerates bitmap strikes and variable instances is not specified here, so such files
     are left to win32u. [OT, APPLE; OWN for the choice]
- FONT-7. These rules may be relaxed only with a PROBE result showing FONT-INV-1 still holds on the
  host fonts plus the synthetic fonts of test FT-N4. The current implementation accepts more
  faces than FONT-6 (which is why FONT-INV-4's 80 % bound must be re-measured with FONT-6). [PROBE]
- FONT-7a. Work package (after v1): whether FONT-6 item 5 can be relaxed, one table kind at a time: (1) the
  embedded and colour bitmap tables (`EBLC`, `EBDT`, `EBSC`, `CBLC`, `CBDT`, `sbix`), (2) Apple's bitmap tables
  (`bloc`, `bdat`, `bhed`), (3) the variable-font tables (`CFF2`, `fvar`). For each kind, a build that accepts
  faces with only that kind's tables runs FONT-INV-1's dumps on the host fonts, the synthetic fonts
  of FT-N4 and FT-N2's font for each table of the kind. The kind may be relaxed only if every dump is
  byte-identical with the index and without it (FONT-7), and only together with blob rules (section 5.3) for
  its faces that have a public source; the run also re-measures FONT-INV-5 item 3 with that kind's files out
  of S. [PROBE]

### 5.3 The blob

- FONT-8. The blob is a one-face sfnt (OT "Table directory": version 0x00010000, then the table count,
  search fields, records sorted by tag, each table 4-byte aligned). It holds **complete copies** of the
  face's `head`, `hhea` and `OS/2` tables and the reduced `name` table of FONT-11, and nothing else except
  FONT-9's `CFF ` table (FONT-11a). The public basis: GDI's enumeration answers come from
  these tables (names from `name` IDs 1, 2 and 4: MS "ENUMLOGFONTEXW structure", OT `name`; weight, style,
  Unicode and code page ranges from `OS/2`: MS "FONTSIGNATURE structure", OT `OS/2`; em size and style
  bits from `head`; ascent and line gap from `hhea`: OT "Recommendations", baseline to baseline). Copying
  `head`, `hhea` and `OS/2` whole, rather than picking fields, means the consumer reads exactly the bytes it
  would read from the original face for them. [OT, MS; OWN design]
- FONT-9. When the face has a `CFF ` table, the blob also has a `CFF ` table holding the first four bytes
  of the original, or all of it when it is shorter (the CFF header: major, minor, header size, offset size;
  Adobe Technical Note #5176).
  Basis: Microsoft's `NEWTEXTMETRICW` documents `NTM_PS_OPENTYPE` for OpenType fonts with PostScript
  outlines, so the presence of CFF outlines is part of the answer. [MS, OT; OWN design]
- FONT-10. The blob's `checkSumAdjustment` and table checksums are not recomputed (the consumer does not
  verify them; PROBE). If the probe shows a difference that a further table would fix (for example
  `DSIG`, which `NTM_DSIG` describes), add that table as a complete copy and record the probe result
  here. [PROBE]
- FONT-11. The blob's `name` table has format 0 and holds only the original's records with name IDs 1, 2
  and 4: all of them, on every platform and in every encoding and language, in their original order,
  with platform, encoding, language and name ID unchanged and their string bytes unchanged (OT `name`).
  `count` is the number of kept records and `stringOffset` is 6 + 12 × count. The storage area holds
  exactly the strings of the kept records, each record's offset pointing at its own bytes; records that
  share one string in the original may share one copy. A face in which a kept record has a language ID of
  0x8000 or above (a language-tag reference of name format 1) is not accepted (FONT-5: its file is
  in-process). Basis: GDI's enumeration names are IDs 1, 2 and 4 (FONT-8). Today's blobs also drop other
  records (FT-E1: ID 6) and average about 650 bytes per face, and acceptance A observed that they give
  dumps byte-identical to those with no index (font-metrics-helper.md section 9, step 1, build A, 12 Nov
  2026). Copying the whole `name` table made the blobs about four times larger per face and the first
  enumeration 77 % slower (step 4, build B). Steps 1 and 2 of the next acceptance run are the probe for
  this rule: if a dump differs, a change to this file widens the set of kept name IDs. [MS, OT, PROBE]
- FONT-11a. The blob contains nothing beyond FONT-8 to FONT-11:
  - no other table (`cmap`, `glyf`, `loca`, `hmtx`, `maxp`, `post`, `kern`, `GSUB`, `GPOS`, `DSIG` and the
    rest), unless FONT-10 adds one with a probe record;
  - no other `name` record and no string bytes that no kept record points at;
  - no bytes between tables beyond the zero padding to 4.
  So its length is exactly 12 + 16 × (number of tables) plus each table's length padded to 4. With `CFF `
  there are five tables: `head` (54 bytes), `hhea` (36), `OS/2` (its original length), `name` (6 + 12 ×
  count + the storage) and the 4-byte `CFF ` header. [OWN]

## 6. The index's faces and metrics

### 6.1 What the index lists in this level

- FONT-12. Data and host files that pass section 5 get kind 1 with one type 1 entry per face, whose
  payload is the same blob as in the face cache. Every other file gets kind 0. The face types 2 (Windows
  FNT faces of `.fon` files) and 3 (sfnt faces that win32u takes through FreeType) are **not written** in
  this level (section 9). [OWN]
- FONT-13. A face's entry carries metrics only when every field of the 80-byte record can be computed by
  rules that have a source (MS, OT, FT-DOC) or a golden-corpus match (7.3); otherwise it carries
  0xFFFFFFFF. An index whose faces all have no metrics is valid and correct (FONT-INV-2); it only gives up
  the enumeration speed-up. [OWN]

### 6.2 Metric rules with a public source

These are in font design units unless said. Where a field is a scaled value, see 6.3 for the size and
rounding.

| Field | Rule | Source |
|---|---|---|
| ntmSizeEM | `head.unitsPerEm` | MS `NEWTEXTMETRICW` ("size of the em square ... in notional units"); OT `head` |
| ntmCellHeight | the font's height in design units, `usWinAscent + usWinDescent` | MS `NEWTEXTMETRICW` ("height, in notional units"); OT "Recommendations", GDI table |
| ntmAvgWidth | `OS/2.xAvgCharWidth` | MS `NEWTEXTMETRICW` ("average width ... in notional units"); OT `OS/2` |
| tmAscent, tmDescent | `usWinAscent`, `usWinDescent`, scaled | OT "Recommendations for OpenType Fonts", baseline-to-baseline distances (GDI TEXTMETRIC table) |
| tmHeight | tmAscent + tmDescent | same |
| tmInternalLeading | `usWinAscent + usWinDescent - unitsPerEm`, scaled | same |
| tmExternalLeading | `max(0, hhea.lineGap - ((usWinAscent + usWinDescent) - (hhea.ascender - hhea.descender)))`, scaled | same |
| tmAveCharWidth | xAvgCharWidth, scaled | MS `TEXTMETRICW`; OT `OS/2` |
| tmWeight | `OS/2.usWeightClass` | OT `OS/2` (usWeightClass matches LOGFONT weights); MS `LOGFONTW` |
| tmItalic | non-zero when `OS/2.fsSelection` bit 0 (ITALIC) is set | OT `OS/2` |
| tmUnderlined, tmStruckOut, tmOverhang | 0 for an enumerated face | MS `TEXTMETRICW` (overhang only for synthesized fonts) |
| tmPitchAndFamily bit 0x01 | set means *variable* pitch | MS `TEXTMETRICW` ("the opposite of what the constant name implies") |
| tmPitchAndFamily bit 0x02 | set for outline (vector) fonts | MS `TEXTMETRICW` (TMPF_VECTOR) |
| monospace inputs | `post.isFixedPitch` non-zero; PANOSE proportion (byte 3) = 9 "monospaced" | OT `post`, OT `OS/2` (PANOSE) |
| integer rounding helper | Windows `MulDiv`: 64-bit product, rounded to nearest, halves away from zero; -1 on overflow or a zero divisor | MS "MulDiv function" |
| FreeType fixed-point helpers, if used | `FT_MulDiv`, `FT_MulFix`, `FT_DivFix`, `FT_RoundFix` as documented | FT-DOC "Computations" |

### 6.3 Metric rules without an independent source (NEEDS-SOURCE)

The current implementation computes these to match what win32u computes. Their only source is Wine's and
FreeType's implementation, so they are named here and not described. For v1 the font metrics helper answers
them ([font-metrics-helper.md](font-metrics-helper.md)); the Windows probe WP-F1 of
[windows-probes.md](windows-probes.md) is the oracle for a later rewrite:

- FONT-N1. The size (in pixels per em) at which `EnumFontFamiliesExW` reports the scaled fields, and the
  exact sequence of integer roundings that produces each scaled field from design units.
- FONT-N2. Which of `post.isFixedPitch` and PANOSE decides bit 0x01, and how the family nibble of
  tmPitchAndFamily (FF_ROMAN, FF_SWISS, FF_MODERN, FF_SCRIPT, FF_DECORATIVE: MS `LOGFONTW` defines what each
  means) is chosen from the font's data.
- FONT-N3. tmFirstChar, tmLastChar, tmDefaultChar and tmBreakChar for an sfnt face (OT `OS/2` gives
  usFirstCharIndex, usLastCharIndex, usDefaultChar and usBreakChar; how GDI derives the four fields from
  them is not documented), and when a face counts as a symbol font for flags bit 1 (OT `cmap` defines the
  Windows Symbol encoding (3,0)).
- FONT-N4. tmMaxCharWidth (which table field, and scaled how).
- FONT-N5. tmDigitizedAspectX/Y for TrueType faces (96 on the probe's display is an observation to be
  recorded, not a rule).
- FONT-N6. Whether `fsSelection` bit 9 (OBLIQUE) also sets tmItalic.
- FONT-N7. The code page word and flags bit 8: what replaces an empty `ulCodePageRange1` (OS/2 version 1
  or later, all code page bits clear).
- FONT-N8. When a face needs `VDMX` (OT `VDMX` says Windows uses it for ascent and descent at listed
  sizes) and how that changes the answer. Conservative rule until then: a face with `VDMX` gets no metrics.

Windows results (the first part of WP-F1: the runners' own fonts, run 3, 11 Nov 2026; 303 faces on
Windows Server 2025 x64 and 275 on Windows 11 Arm64, the runners d3d9-tables.md names). For the rewrite
after v1 only; v1 keeps the helper.

- FONT-N2, the family nibble: settled [WIN, run 3; no mismatch on any face of either runner]. A fixed-pitch
  face (`post.isFixedPitch` not 0) gets FF_MODERN. Otherwise PANOSE family kind 3 gives FF_SCRIPT and 4
  FF_DECORATIVE; otherwise PANOSE serif style 0 or 1 gives FF_DONTCARE, 2 to 10 FF_ROMAN and 11 to 15
  FF_SWISS. No installed fixed-pitch face has family kind 3 or 4, so the order of the first two tests is
  open. Bit 0x01 is set exactly when the face is not fixed pitch; `post.isFixedPitch` and PANOSE
  proportion 9 agree on every face, so which of them decides is open.
- FONT-N3: settled for faces without a Windows Symbol `cmap` (3,0), apart from tmLastChar [WIN, run 3;
  297 of 299 such faces on x64, 271 of 271 on Arm64]: tmFirstChar = usFirstCharIndex, tmBreakChar = the
  larger of usFirstCharIndex and 2, tmDefaultChar = tmBreakChar - 1; usDefaultChar and usBreakChar play no
  part. The exception is MingLiU_MSCS and its `@` face (x64 only): usFirstCharIndex 0, but 32, 1 and 2.
  The four symbol faces (Marlett, Symbol, Webdings, Wingdings; usFirstCharIndex 0xF020 or 0xF030) give
  tmFirstChar 0, tmDefaultChar 31 and tmBreakChar 32. tmLastChar differs from usLastCharIndex on 75 of
  the 299 x64 faces and is open.
- FONT-N5: 96 and 96 at 96 dpi on every face (an observation, as the rule says).
- FONT-N6, FONT-N7: no installed face has `fsSelection` bit 9 or an empty code page range, so these need
  WP-F1's synthetic fonts.
- FONT-N1, FONT-N4, FONT-N8: open; the data is with the lead for the golden-corpus work.

### 6.4 Three ways to fill the gap without reading Wine

**Decided for v1 (11 Nov 2026): route 3.** The metrics, the type 2 and type 3 entries and the
choice between type 1 and type 3 come from the font metrics helper, a separate LGPL program whose contract
is [font-metrics-helper.md](font-metrics-helper.md). That file supersedes FONT-12's "not written in this
level" and FONT-13 for v1: the index side writes what the helper answers, under the checks of its section
6. Route 1 (golden corpus) can replace the helper after v1.

1. **Golden corpus (recommended).** On the Mac, with the reference engine and *without* our index, run
   `fontenum.exe dump` once over the host fonts and once over a synthetic set (test FT-N4: fonts
   generated by a script of ours that vary unitsPerEm, win ascent and descent, line gap, xAvgCharWidth,
   PANOSE bytes, isFixedPitch, fsSelection, first and last char indexes, cmap encodings and VDMX presence).
   Convert the dump into a table "file, face index, every NEWTEXTMETRICW field" (the face is identified by
   its names, which come from the font file). That table is an observation of behaviour and becomes the
   crate test oracle. The implementer then writes rules for FONT-N1 to FONT-N7 that reproduce it, on
   Linux, with crate tests only. A face whose inputs fall outside what the corpus covers carries no metrics.
   This needs one Mac run. [PROBE]
2. **Record from the engine.** At index build time the controller runs a helper in a throwaway environment
   without the index, records the metrics win32u answers per face, and writes them into the index. Exact by
   construction, but it reads data back from an environment (FONT-INV-3), adds an engine run to index
   builds and needs `GetFontFileInfo`-style mapping from realized fonts to files. A design change for the
   lead to decide; not specified further.
3. **Keep the metrics code as LGPL.** Move today's metrics computation into a separate LGPL helper program
   (engine class) that the controller runs and whose output it copies into the index, so the controller
   stays own code. Fastest for 17 Nov; the rewrite then covers only sections 4, 5 and 6.1.

## 7. Tests the implementation must pass

### 7.1 Existing tests (re-expressed as cases; the implementing lane does not get their code)

From the face cache module: `minimal_sfnt_keeps_what_win32u_reads`, `refused_like_win32u`,
`collections_give_every_face`, `cache_layout_is_checked`, `parses_the_hosts_fonts`. From the index module:
`freetype_arithmetic`, `sfnt_metrics_like_win32u`, `symbol_cmap_and_bad_cmaps`, `fon_faces_like_freetype`,
`damaged_fonts_do_not_panic`, `index_layout_is_checked`, `indexes_the_hosts_fonts`. The cases that stay
valid under this specification:

| # | Input | Expected |
|---|---|---|
| FT-E1 | a single-face TrueType font with `head` (54 bytes), `hhea` (36), `OS/2` (96, vendor `Test`), `name` with records (3,1,0x409) IDs 6, 1, 4 and (1,0,0) ID 2, and a `CFF ` table | one face; the blob is an sfnt whose `head` and `OS/2` equal the originals byte for byte, which has `hhea`, `name` and a `CFF ` table; its `name` holds exactly the IDs 1, 2 and 4 in the original order with the original platform, encoding and language, and no ID 6 (FONT-11) |
| FT-E2 | the same font without `CFF ` | the blob has no `CFF ` table |
| FT-E3 | FT-E2 plus an `EBDT` table; plus a `CBDT` table | in-process |
| FT-E4 | FT-E2 with the `OS/2` record's length set to 78 | in-process |
| FT-E5 | FT-E2 with a table offset of 0xFFFFFFF0 | in-process |
| FT-E6 | the first 20 bytes of FT-E2; the 4 bytes 00 01 00 00; an empty file; `wOFF` followed by zeros | in-process |
| FT-E7 | a `ttcf` collection declaring 2 fonts whose two offsets point at the same sfnt | two faces, each with "declared faces" 2 |
| FT-E8 | the face cache for the list `/nonexistent/a.ttf`, `/System/Library/Fonts/Helvetica.ttc` | passes the reader check; flipping a bit of the total length, cutting 4 bytes off the end, or setting a kind to 5 makes it fail |
| FT-E9 | the index built for a temporary data directory and a short host list | passes the reader check; the same corruptions as FT-E8, a wrong metrics size and a metrics index past the count make it fail |
| FT-E10 | the host fonts (only where `hostfonts::list()` returns a list) | builds within the cap and passes the check; at least 80 % of files get faces (FONT-INV-4, re-measured under FONT-6); the type 1 blobs average at most 768 bytes per face (FONT-INV-5, item 1) |
| FT-E11 | every font of FT-E1 to FT-E7 truncated at every length, and with every byte of its directory and `name` table flipped | no panic; each result is in-process or a blob that passes the reader check |

The cases of `freetype_arithmetic`, `sfnt_metrics_like_win32u`, `symbol_cmap_and_bad_cmaps` and
`fon_faces_like_freetype` test rules this level does not implement (6.3 and section 9). They are replaced
by the golden-corpus tests (FT-N1) when route 1 of 6.4 is taken.

### 7.2 New tests

| # | Input | Expected |
|---|---|---|
| FT-N1 | every face of the golden corpus (6.4, route 1) | the index's metrics record equals the recorded NEWTEXTMETRICW fields, or the face has no metrics |
| FT-N2 | a font with each table of FONT-6 item 5 added in turn | in-process |
| FT-N3 | FT-E2 with a duplicate `OS/2` record; with a zero-length table; with a name string running past the table | in-process |
| FT-N4 | the synthetic font set (6.4) | builds; every face is either a correct blob (probe) or in-process |
| FT-N5 | a data directory with a symbolic link to a font, a subdirectory and a non-font file | the link's target is listed as a regular file; the subdirectory is not listed; the non-font file is in-process; names are sorted by bytes |
| FT-N6 | building twice with the same inputs; then touching one data file | the same file name and bytes; then a new fingerprint |
| FT-N7 | an index or cache that would exceed its cap (a host list repeating a large font) | no file, `current` returns None |
| FT-N8 | a host path outside `SYSTEM_READ`, and one that is a symbolic link into it | in-process; accepted (canonical path inside) |
| FT-N9 | a face whose `name` (format 0) has records with IDs 0 to 6, 16 and 17 in 13 languages on platforms 1 and 3, two of them sharing one string; the same face with `name` format 1, once with a language-tag reference (0x8000) on an ID 6 record only and once on an ID 4 record | the blob's `name` is format 0 with exactly the ID 1, 2 and 4 records in original order and their strings unchanged, and the blob's length equals FONT-11a's sum; the format 1 face with the reference on ID 6 is accepted the same way; the one with the reference on ID 4 is in-process (FONT-11) |
| FT-N10 | FT-E2 with `cmap`, `glyf`, `loca`, `hmtx`, `maxp`, `post`, `DSIG` and `GSUB` tables added | the blob's tables are exactly `OS/2`, `head`, `hhea` and `name`, sorted by tag, and its length equals FONT-11a's sum |
| FT-P1 | `font-index` with, for two engine keys A and B, files of 1, 3, 8 and 10 days' age, complete and degraded; an old-format `<16 hex>-1.index` of 8 days; a `.tmp` of 2 hours and one of 10 minutes; a link to a file outside; then 70 files of engine C aged 2 to 6 days; then write a new index for A | A and B each keep their newest complete and newest degraded file; every other file older than 7 days, the old-format file and the 2-hour `.tmp` are gone; the 10-minute `.tmp` and every file under 24 hours stay; the link is removed without touching its target; with C's files, the oldest of the non-newest go until 64 remain (section 4.3, pruning) |

### 7.3 Engine probes (Mac, reference engine)

- `scripts/engine-probes.py --only faces`: `faces.exe` output with and without the face cache must be
  identical (FONT-INV-1).
- `scripts/engine-probes.py --only fontindex`: `fontenum.exe dump` with and without the index identical,
  64-bit and WoW64, and the `bench` timings (FONT-INV-4, FONT-INV-5).

## 8. What could not be specified without Wine as the only source

FONT-N1 to FONT-N8 (section 6.3), and, for section 9, the payload layouts of face types 2 and 3 and the
rules that fill them. Everything in sections 4, 5 and 6.1 has a public source or is our own.

## 9. Not in this level: FreeType-branch and bitmap faces

The current index also describes faces that win32u's OpenType reader refuses and FreeType loads (fonts
with embedded bitmaps such as Tahoma and Courier New, Apple bitmap-only fonts) as face type 3, and the
Windows FNT fonts of the engine's `.fon` files as face type 2. The payloads of both types carry fields of
win32u's internal structures (the FreeType branch's flags, a bitmap size record, raw name records), so
their layout and the rules that fill them come from Wine and FreeType internals (NEEDS-SOURCE). Public
material exists for the inputs (MS: "Windows 3.x font file format" for FNT headers; OT `EBLC`; APPLE
`bhed` and `bloc`) but not for what win32u makes of them. In this level such files are in-process. A later
level can take them on with the golden-corpus method.

## 10. Size

- Sections 4, 5 and 6.1 (formats, file and face rules, blobs, index without metrics): about 700 lines of
  Rust and 400 lines of tests, replacing `hostfaces.rs` (655 lines) and the non-metrics part of
  `fontindex.rs`. One to two days of implementation plus one Mac probe run.
- Metrics by the golden corpus (6.4 route 1): one Mac run to record the corpus, then about 400 lines of
  rules and tests; the time depends on how many iterations FONT-N1 to FONT-N3 need. Three to five days.
- Section 9: not estimated.
