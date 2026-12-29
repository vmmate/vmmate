# Boundary specification: the font metrics helper (v1, route 3)

Written on 11 Nov 2026. Decision of 11 Nov 2026 (route 3 of
[controller-font-index.md](controller-font-index.md) section 6.4 for v1).

## 1. Why there are two programs

The face cache and the font index ([controller-font-index.md](controller-font-index.md)) are re-implemented
rewritten in the controller, which stays our own code. The rules that decide the per-face metrics
(FONT-N1 to FONT-N8), which faces FreeType rather than win32u's OpenType reader takes, and the contents of
face types 2 and 3 have no source except Wine and FreeType. For v1 they stay in a separate small program, the
**font metrics helper**, built by a separate lane that may read today's code and Wine's. The helper is
GPL-3.0-or-later (own class, basis `own-ported`; originally LGPL when split on 11 Nov 2026, moved to
GPL-3.0-or-later on 23 Dec 2026, with its source in the whole-app source archive rather than the engine
drop) and is never linked into the controller: the controller starts it as a separate process and
reads its output, a file format of ours defined here. Neither side needs the other's code; this file is the
whole contract.

| Side | Lane | May read |
|---|---|---|
| index (controller) | the clean controller lane | the specifications, this file, public sources |
| helper | the helper lane | today's `fontindex.rs` and `hostfaces.rs` (main at `04ce0999c`), Wine, FreeType |

The helper lane never sends code or code-derived notes to the index side. Questions about this contract go
to the lead and are answered by a change to this file.

## 2. The program

- Name: `vmmate-fontmetrics`. It is shipped in the app next to the controller executable (the same
  directory as `std::env::current_exe()` of the controller). The environment variable
  `VMMATE_FONT_METRICS_HELPER`, when set to an absolute path, overrides the location (tests and the Mac
  operator's A/B). It is a native arm64 Mac program; it also builds for the Linux host, so its tests and the
  protocol tests run in the Linux pregate.
- It reads only the font files named in its requests. Those are the engine's data fonts and host files
  under `policy::SYSTEM_READ` (FONT-1 and FONT-INV-3 of controller-font-index.md): files that the
  controller's engine install and macOS provide, never a file read back from an environment or one a guest
  can write. It writes nothing but its standard output and
  standard error, opens no network connection, starts no process and reads no environment variable except
  those listed here. It needs no privileges.
- Command lines (nothing else is accepted; any other command line exits with status 2):
  - `vmmate-fontmetrics --version` prints one line, `vmmate-fontmetrics <protocol> <revision>`, both
    decimal, and exits 0. `<protocol>` is 1 for the format in this file. `<revision>` is the helper's own
    number, bumped whenever the same input file could give different output.
  - `vmmate-fontmetrics --batch 1` reads requests from standard input until end of file and writes one
    response per request, in request order, to standard output, then exits 0. The `1` is the protocol
    version the caller speaks; any other value exits with status 2 before reading anything.
- Exit statuses: 0 after a complete batch or `--version`; 2 for a command line it does not accept; 3 for a
  request it does not accept (section 3); 4 when a write to standard output fails (also for `--version`, for
  example with standard output closed); 5 after a complete batch
  in which at least one file was abandoned at the per-file deadline, or answered status 0 without parsing
  because earlier abandoned parses still ran (those answers are correct but depend on timing, IDX-6). A
  helper that is killed
  by a signal has no exit status; the controller treats that as a failure (IDX-6).
- Standard error is free text for diagnostics. The controller keeps at most its first 64 KiB in the
  controller log and never parses it.

## 3. Requests (standard input)

All integers little-endian.

| Field | Size | Meaning |
|---|---|---|
| path length | u32 | 1 to 4096 |
| path | bytes | the absolute path of one font file, UTF-8, no NUL |

The controller sends only paths that already passed FONT-1 (a regular file, 1 byte to 256 MiB, and for host
files under `policy::SYSTEM_READ`), canonicalised. Canonical means the result of `std::fs::canonicalize`
(realpath) on the path the index lists: absolute, no symbolic link in any component, no `.` or `..`
component, no empty component and no trailing `/` (on the Mac, `/private/var/...`, never `/var/...`). For
a data file the controller canonicalises `<data font directory>/<name>`, so a data file entry that is a link
is sent as its target; the record keeps the bare name (controller-font-index.md section 4.2). The helper
walks the path one component at a time without following links and opens each directory for reading, so
it needs read permission (not only search permission) on every directory of the path. A path that
contains a link, or a directory the controller's user cannot read, is answered with status 0; that answer
is correct (FONT-INV-2), so the controller does not check permissions itself. On the Mac, the host files
that can reach the helper are those under `/System` and `/Library/Fonts` (FONT-1); macOS installs every
directory on those paths readable by all users. Fonts under `~/Library/Fonts` are not under
`policy::SYSTEM_READ`, so FONT-1 keeps them in-process and they are never sent.

A request with a length outside 1 to 4096, a path that is not absolute UTF-8 or contains a NUL, or input
that ends inside a request (inside the length field or the path) ends the batch: the helper writes nothing
more after the responses already written and exits with status 3. Input that ends between two requests is
the normal end of the batch.

## 4. Responses (standard output)

One response per request:

| Field | Size | Meaning |
|---|---|---|
| magic | 4 bytes | `MFM1` |
| status | u32 | 0 = in-process (the helper is not certain of every face; win32u handles the file itself), 1 = faces |
| face count | u32 | 0 for status 0; 0 to 256 for status 1 (0 = the file adds no face) |
| faces | | `face count` face records |

A face record, for faces 0, 1, 2, ... of the file in order:

| Field | Size | Meaning |
|---|---|---|
| record length | u32 | from the start of this field to the end of the padding; a multiple of 4; at most 65,536 + 112 |
| face type | u32 | 1 = an sfnt face win32u's own OpenType reader takes; 2 = a Windows FNT face of an NE `.fon` file; 3 = an sfnt face that FreeType loads and win32u's reader refuses |
| declared faces | u32 | the number of faces the file declares (the same value in every record of a file) |
| sfnt offset | u32 | type 1 and 3: the byte offset of this face's table directory in the file; type 2: 0 |
| has metrics | u32 | 0 or 1 |
| metrics | 80 bytes | the metrics record of [controller-font-index.md](controller-font-index.md) section 4.2 (fields in that order; `tmCharSet` 0 for types 1 and 3 and the FNT header's charset for type 2; the `flags` and code page word as defined there); 80 zero bytes when `has metrics` is 0 |
| payload length | u32 | type 1: 0. Types 2 and 3: 1 to 65,536. A face whose payload would be larger makes its file status 0; the helper bounds every copy it makes for a payload (names, bitmap data) to this limit, so it never allocates more than the limit for one face |
| payload | bytes | types 2 and 3: the entry payload exactly as the index stores it (section 5) |
| padding | 0-3 bytes | zeros, to a multiple of 4 |

The helper answers status 0 for a file it cannot open or read, a file larger than 256 MiB, a file with more
than 256 faces, and any file it is not certain about; that answer is always correct (FONT-INV-2). It
answers each request within 2 seconds of reading it (a bounded parse: every offset and length checked
against the file before use).

- DIAG-1. For every status 0 answer the helper writes one line to standard error,
  `vmmate-fontmetrics: status 0: <reason>: <path>`, where `<reason>` is the first that applies of:
  - `path`: a link, or a directory it cannot read (section 3);
  - `open`: it cannot open or read the file;
  - `size`: the file is larger than 256 MiB;
  - `faces`: the file has more than 256 faces;
  - `payload-limit`: a face's payload would be larger than 65,536 bytes;
  - `deadline`: the parse was abandoned at the per-request deadline, or skipped because earlier abandoned
    parses still ran (exit status 5);
  - `uncertain`: any other reason.
  `<path>` is written as Rust's `str::escape_debug` gives it, so backslashes and both quote characters are
  escaped as well as control characters (a backslash becomes two, `"` becomes `\"`, a newline `\n`).
  The lines are diagnostics for section 9 step 3. The controller still never parses standard error and
  only copies its first 64 KiB into its log (section 2), which holds a line for every file of a host font
  set of today's size.

## 5. Payloads of face types 2 and 3

The payload bytes are opaque to the index side: it copies them into the index entry unchanged, and engine
patch 0041 reads them. Their layout is the helper's and patch 0041's shared format, documented here so
that both stay in step; the index side does not interpret it.

- Type 3 (FreeType face): u32 ntm flags, u32 weight, u32 version, u32 font signature [6] (fsUsb[4],
  fsCsb[2]), u32 bitmap (1 = not scalable), i32 size [6] (width, height, size, x ppem, y ppem, internal
  leading of the first bitmap strike; zeros when scalable), u32 name count; per name: u16 platform id, u16
  encoding id, u16 language id, u16 name id, u16 length in bytes, u16 0, the name bytes, zeros to a multiple
  of 4.
- Type 2 (FNT face): u32 ntm flags, u32 weight, u32 0, u32 font signature [6], i32 size [6] (as above),
  u16 family, style and full name lengths in UTF-16 units without the NUL, u16 0, then the three names as
  NUL-terminated UTF-16LE strings.

## 6. What the index side does with a response

- IDX-1. For each file it would have listed (FONT-1 passed), the controller sends one request, all files of
  one index build in one batch, data files first, then host files, in index order.
- IDX-2. Status 0: the file's record is kind 0 (in-process).
- IDX-3. Status 1 with 0 faces: kind 1 with 0 faces (the file adds nothing).
- IDX-4. Status 1 with faces: the record is kind 1 with one entry per face record, in order, unless IDX-5
  applies. A type 1 face gets the blob the index side builds itself (FONT-8 to FONT-11) for the table
  directory at `sfnt offset`; types 2 and 3 get the payload. The entry carries the metrics when `has
  metrics` is 1, else no metrics.
- IDX-5. The record is kind 0 instead when any of these holds: a type 1 face that FONT-6 does not accept;
  a type 1 face whose `sfnt offset` is not the one FONT-3 gives for that face index; a type 2 face in a file
  that does not start with `MZ`; a type 3 face in a file that does start with it; declared-faces values that
  differ within the file, or more face records than declared faces. (The helper's view and the index side's
  view of a file must agree before the index uses either.)
- IDX-6. A response that breaks this format (bad magic, a status other than 0 or 1, a count above 256, a
  record length that is not a multiple of 4, too small, or larger than the limit, a face type other than 1
  to 3, a `has metrics` other than 0 or 1, a payload length that does not fit its record or is non-zero for
  type 1), output that ends inside a response (fewer bytes than the response's own lengths announce), a
  helper that exits before answering every request, exits with a status other than 0 or 5 (or with 5
  before answering every request), is killed by a signal
  (for example `panic=abort` on a parser bug, or SIGBUS when a mapped font file is truncated while it is
  read), or takes more than 2 seconds per request plus 10 seconds in total: the controller stops reading,
  kills the helper (by its own child handle) if it still runs, waits for it, and makes the file whose
  response was incomplete or invalid and every later file kind 0. Files with a complete valid response
  before that point keep it, and the index is marked degraded (CACHE-3). A helper that answers every
  request validly and then exits with status 5: every file keeps its answer, and the index is marked
  degraded, so that timing-dependent status 0 answers are not kept for good. A batch succeeds only if every
  request got a complete valid response and the helper then exited with status 0.

  When the helper cannot be used at all, the index is built without it: files that FONT-3 and FONT-6
  accept get type 1 entries without metrics, and every other file is kind 0. Two cases depend only on the
  helper file, so such an index is **not** marked degraded: the file is missing, or its `--version` line
  (section 2's form) reports a protocol other than 1. CACHE-2 makes a new or changed file give a new
  index. Every other case may be temporary, so the index is marked degraded (CACHE-3) and the helper is
  tried again later: the file exists but cannot be started; `--version` exits with a status other than 0,
  is killed, prints no line or a line not of section 2's form, or takes more than 2 seconds; or `--batch 1`
  cannot be started after `--version` succeeded. The face cache (VMMFACE1) does not depend on the helper.
- IDX-7. The controller finds the helper as section 2 says (`vmmate-fontmetrics` in the directory of the
  controller executable, or the absolute path in `VMMATE_FONT_METRICS_HELPER`), and runs it twice per index
  build, and only then: first `--version`, which must answer within 2 seconds, then `--batch 1`. When a
  valid index exists for the current fingerprint, no helper process starts. It starts it each time with an empty environment, standard input and output as pipes,
  standard error as a pipe it drains into its log, the controller's own user, and no inherited file
  descriptors. It writes all requests from a separate thread (or before reading, if the request bytes fit
  the pipe buffer) so that neither side can block the other.

## 7. Caching: the helper runs only when the index is built

- CACHE-1. The index file is the cache. The helper runs only while an index is being built, which happens
  only when no valid index exists for the current fingerprint (controller-font-index.md section 4.3).
- CACHE-2. The fingerprint also covers the helper file: its size and modification time, both absent when
  the file is missing. The `--version` line is not part of the fingerprint; the controller reads it only
  while it builds an index (IDX-7). A new or replaced helper therefore gives a new index on the next start,
  and an unchanged helper never runs again for an unchanged font set, not even `--version`. The helper's
  `<revision>` goes to the controller log; a helper whose output changes is shipped as a new file.
- CACHE-3. A build whose batch fails part-way (the response and process failures of IDX-6, after
  `--version` succeeded), whose helper exits with status 5, or that could not use an existing helper for a
  reason IDX-6 calls possibly temporary, is still written (it is valid and correct, only slower to enumerate) but
  under a fingerprint that also includes the word `degraded` and the hour (UTC), so that the next start in a
  later hour tries the helper again instead of keeping the degraded index forever.
- CACHE-4. No other cache: the helper keeps no state between runs and writes no file.

## 8. Tests

Index side (clean lane, crate tests with a fake helper: a small script or test binary of ours that speaks
this protocol):

| # | Fake helper answers | Expected index |
|---|---|---|
| HB-1 | status 0 for every file | every file kind 0; index valid |
| HB-2 | status 1, 0 faces | kind 1 with no entries |
| HB-3 | one type 1 face, metrics, for a file FONT-6 accepts | kind 1, one type 1 entry with the index side's blob and the 80 metrics bytes copied |
| HB-4 | one type 1 face for a file FONT-6 refuses (an `EBLC` table) | kind 0 (IDX-5) |
| HB-5 | type 3 face with a 100-byte payload | the payload copied byte for byte |
| HB-6 | type 2 face for a file that starts with `MZ`; and for one that does not | copied; kind 0 |
| HB-7 | each malformation of IDX-6 in turn (bad magic, status 2, count 257, length 6, length 70,000, type 4, has metrics 2, type 1 with payload) | that file and every later file kind 0; earlier files as answered |
| HB-8 | the helper exits 1 after the second response; exits 3 after the second response; kills itself with SIGKILL after the first response; writes half of the second response and exits 0; sleeps 5 s; is missing; prints protocol 2 | as IDX-6: the files before the failure as answered, that file and every later file kind 0, degraded (CACHE-3), except missing and protocol 2, which give the no-helper index |
| HB-10 | a type 3 face with a 65,536-byte payload | copied byte for byte |
| HB-11 | every request answered, then exit 5 | every file as answered; the index is degraded (CACHE-3) |
| HB-9 | the same font set built twice | the helper runs once, `--version` included (CACHE-1, CACHE-2); a helper file with another size or modification time runs it again |
| HB-12 | the helper file exists but is not executable; `--version` exits 1; `--version` sleeps 5 s; `--version` prints `vmmate-fontmetrics 1 1` and `--batch 1` cannot be started (the file is removed between the two runs) | the no-helper index, degraded (CACHE-3) |

Helper side (helper lane): `--version` and `--batch 1` argument handling; the request errors of section 3;
truncated, empty, oversized and 257-face files answer status 0; 10,000 random byte flips of each font in the
test corpus never crash, hang or break the format; and the metrics, face types and payloads equal today's
index for the host fonts and the engine's data fonts (section 9).

## 9. Acceptance (behaviour, not code): Mac operator, two builds

Build A: main at `04ce0999c` (or the last main before the clean index lands). Build B: the branch with the
clean index and the helper. Same engine (reference engine), same host font set, a throwaway environment
each, `scripts/nocrash.sh` first.

1. Engine probe `fontindex` (`tests/engine/fontenum.c` `dump` mode: every `EnumFontFamiliesExW` answer for
   every charset and pitch value, every face's `GetTextMetrics`/`GetOutlineTextMetrics` at three heights),
   64-bit and WoW64: the dump with build B's index must be byte-identical to the dump with build A's index
   and to the dump with no index at all (`VMMATE_FONT_INDEX=0 VMMATE_FACE_CACHE=0`). Record the sha256 of
   each dump.
2. `faces.exe` output and the HKLM `Fonts` and HKCU `External Fonts` registry exports: identical across the
   three runs.
3. Coverage (FONT-INV-4): from the two index files, count the faces that have metrics and the files that
   are kind 1. Build B must have at least 80 % of build A's count for each. Report both numbers and the list
   of files that are kind 1 in A and kind 0 in B, giving for each file the face types A's index lists and
   the helper's DIAG-1 line for it from B's controller log (none means the helper answered faces and the
   index side made the file kind 0 under IDX-5). Expected: files with a type 1 face in A that FONT-6
   refuses (a version-0 `OS/2` table, or a table of FONT-6 item 5 such as `bdat`, `sbix` or `fvar`).
   FONT-6 governs only type 1 faces. A file that A lists with type 2 or 3 faces and B loses has a DIAG-1
   line, and the report names its reason. Report separately the files with reason `payload-limit` and the
   files with reason `path`. The `path` list must have no file under `/System/Library/Fonts` or
   `/Library/Fonts`.
4. Size and speed: FONT-INV-5 of controller-font-index.md, items 1 to 3. Report for both builds: the index
   file's size; the type 1 entries' payload total and their count; the `bench` mode's first, second and
   third enumeration as medians of 10 rounds run alternately in one session (A, B, S, A, B, S, ...; build S
   as FONT-INV-5 item 3 defines it), with the ratios B/A and S/A and the difference B - S; and the index
   build time from the controller log. A miss of any item is a failure of step 4. The type 1 blobs are built by the
   index side (IDX-4: FONT-8 to FONT-11a), so items 1 and 2 belong to it. The helper's share of the index
   is its type 2 and 3 payloads and the metrics records.
5. Robustness: the truncated, bad-version and bad-record index files of today's probe still give the
   no-index answers with build B's consumer (unchanged patch 0041).

Acceptance A (12 Nov 2026, the train lead, reference engine ref1 r47; build A main 42ba59c7b, build B
controller 0b968ea3 with Direct3D 73c92759):
- Steps 1, 2 and 5 passed.
- Step 3 passed the bar: faces with metrics A 735, B 715; kind 1 files A 319, B 302. The 17 lost files
  contain `bdat`, `fvar` or `sbix` tables, and the run recorded no reasons (DIAG-1 has been added since).
- Step 4 failed: first enumeration A 4.48 ms, B 7.95 ms. B's index was 1.70 MB against 0.55 MB; its type 1
  blobs totalled 1.59 MB for 625 faces against 0.44 MB for 677, because FONT-8 as then written copied the
  whole `name` table.
FONT-8, FONT-11 and FONT-11a now bound the blob, and FONT-INV-5 states the budget that step 4 checks.

Any difference in 1 or 2 is a failure of the clean index or the helper. Which one is found by swapping:
build B's index side with a helper that answers status 0 for every file must give the no-index dump.

Recorded choices of the controller lane (through the lead, 11 Nov 2026): the lookup and start
order of IDX-7 and the file names and fingerprint tag of controller-font-index.md section 4.3 are as written
here; the helper lane builds against the same text. Decisions on its hand-in questions (later on 11 Nov):
the `--version` line left the fingerprint, so no helper process starts while a valid index exists
(CACHE-2); only a missing helper file or another protocol gives a no-helper index that is kept, and every
other failure to use an existing helper, including `--batch 1` failing to start after `--version`
succeeded, is degraded and retried like exit status 5 (IDX-6, CACHE-3).

Decisions on the helper lane's questions (through the lead, 11 Nov 2026): `tmCharSet` is 0 for
sfnt faces and the FNT header's charset for type 2 faces, as today's index writes it (controller-font-index.md
section 4.2); the payload limit stays 65,536 bytes, with the helper's copies bounded to it (a file with a
face over the limit is status 0); it is raised only if the Mac comparison's "limit" list puts section 9
step 3 below 80 %; signal deaths, output that ends inside a response, and input that ends inside a request
are as IDX-6 and section 3 now say; the paths are canonical as section 3 defines; exit status 5 marks a
batch with abandoned or skipped parses, and the index treats it as
degraded. From the helper lane's fix round (through the lead, later on 11 Nov): status 4 also covers
`--version` when its write fails, and the index treats it as IDX-6 treats every status other than 0 and 5
(a failure; the index is degraded and retried). The helper's revision is now 2, because the bounded `.fon`
face-name scan can change the answer for a malformed file; a new revision ships as a new file (CACHE-2).

## 10. Size

- Helper lane: the program shell (arguments, framing, bounded reads, per-request timeout) about 250 lines,
  plus today's parsing and metrics code moved unchanged (about 1,900 lines with its tests); one to two days.
- Index side: the client (spawn, writer thread, response validation, IDX-5 checks, CACHE-2/3) about 300
  lines plus the HB tests; part of the controller lane's font block.
