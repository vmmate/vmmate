# funcdisc ground-truth corpus

Small C and C++ programs built into Windows PE images (x86_64 and i386) by two compilers, with
ground truth for every function start taken from debug info. The function discoverer gets the
stripped copy of each binary and must not use symbols; the truth files score it. Build outputs
never live in the repository: they go to `${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/funcdisc/corpus` (override with
`FUNCDISC_WORK` or `FUNCDISC_CORPUS`).

## Rebuild (one command)

```sh
crates/vmmate-x86-funcdisc/corpus/build.sh
```

It needs the distro mingw-w64 gcc (`x86_64-w64-mingw32-gcc/g++`, `i686-w64-mingw32-gcc/g++`),
llvm-mingw unpacked under `${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/funcdisc/toolchains/` (or `LLVM_MINGW=<dir>`) and an
`llvm-dwarfdump` (llvm-mingw does not ship one: on Ubuntu `apt-get install llvm-18`, or set
`LLVM_DWARFDUMP`). It wipes and rebuilds the output directory in a few seconds, then runs
`truth.py`. Rerun only the truth step with `python3 -I truth.py <corpus-dir> [name ...]`.

Toolchains used for the current corpus (`${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/funcdisc/toolchains/MANIFEST.tsv`):

| toolchain | version | sha256 |
|---|---|---|
| llvm-mingw | 20261104, `llvm-mingw-20261104-ucrt-ubuntu-22.04-x86_64.tar.xz` (clang 23.1.5) | `919380403de87dca3c581c2053230cd298af5e891286628ba0613b7fed370926` |
| mingw-w64 gcc (Ubuntu 24.04) | 13-win32, package 13.2.0-6ubuntu1+26.1, binutils 2.41.90 | distro package |
| llvm-dwarfdump | Ubuntu llvm-18 (18.1.3) | distro package |

## What is in it

Sources (`src/`):

- `switches.c`: dense, holey and sparse switches (jump tables and compare trees), a switch whose
  arms are sibling tail calls, a byte classifier switch, static functions reachable only through
  a function-pointer table (`g_ops`), direct, mutual and deep recursion, varargs, a 16 KiB frame
  (`__chkstk`, `UWOP_ALLOC_LARGE`), `alloca` and a VLA (frame pointer, `UWOP_SET_FPREG`),
  `__attribute__((cold))` and unlikely paths (gcc `.cold` fragments), noreturn helpers with
  code right after the call, stdcall and fastcall on i386.
- `interp.c`: a bytecode VM with a dense-switch dispatcher and a computed-goto dispatcher
  (labels-as-values table, indirect jumps), static runners reachable only through a table, a
  hash switch, cold and noreturn trap paths.
- `cxxexc.cpp`: throw/catch/rethrow, nested try, a function-try-block constructor, RAII
  destructors (cleanup and landing-pad code), noreturn throw-only helpers, virtual methods and
  vtables, pure virtuals, multiple inheritance (this-adjusting thunks), templates, lambdas
  through `std::function`, `std::sort`. Links the static C++ runtime, so these binaries
  carry around a thousand library functions.
- `corpusdll.c` + `corpusdll.def`: a DLL with named exports, an ordinal-only export (@42
  NONAME), two data exports, an export forwarder (`fwd_GetCurrentProcessId =
  KERNEL32.GetCurrentProcessId`), a TLS callback (`.CRT$XLB`) plus DllMain, static callbacks
  only reachable through an exported table, a stdcall export.
- `dllhost.c`: an exe that imports the matching DLL through its import library (import
  thunks, data import, the forwarded import).

Matrix: {mingw gcc, llvm-mingw clang} x {x64, x86} x {-O0, -O2, -Os} x {switches, interp,
cxxexc, corpusdll, dllhost} = 60, plus clang -O2 `-cfg` (`-mguard=cf`: GuardCFFunctionTable
in the load config) and `-cv` (`-gcodeview -Wl,--pdb=`, plus the COFF symbol table) variants for
each target and program = 20, so 80 binaries. gcc -O2/-Os add `-freorder-blocks-and-partition`
(gcc ignores it for C++ on x64 SEH; i686 C++ and all C get `.cold` fragments); clang -O2 adds
`-mllvm -hot-cold-split=true -mllvm -hotcoldsplit-threshold=-1` (`.cold.N` functions in C++).
All exes run under Wine 9 and print the same checksum for every build of a program.

Per binary `<name>` (e.g. `switches-gcc-x86-O2`, `cxxexc-clang-x64-O2-cv`):

| file | what |
|---|---|
| `<name>.exe` / `.dll` | built with `-g` (DWARF; codeview for `-cv`), COFF symbol table |
| `<name>.stripped.exe` / `.dll` | `strip --strip-all` copy: **the discoverer's input** |
| `<name>.pdb` | `-cv` builds only |
| `<name>.truth.tsv` | ground truth (below) |
| `<name>.meta.json` | arch, compiler and version, opt, variant, flags, image base, entry rva, `.text` and executable sections, stripped sha256, a check that the stripped code bytes equal the unstripped ones, truth counts by kind and source |

Plus `BUILD.tsv` (one line per binary with its flags), `SUMMARY.tsv` (truth counts per
binary), `logs/` (compiler output) and `lib/` (def files, import libraries).

## Truth format

`<name>.truth.tsv`, tab separated, sorted by rva, one row per address:

```
rva	size	kind	name
0x1450	147	func	dense_switch
0x8493	34	cold	hot_with_cold_path.cold
0x86b0	6	thunk	_atoi
0x2c70	-	func	___chkstk_ms
```

- `rva`: 0x hex, relative to the image base. `size`: bytes, or `-` when unknown.
- `kind`: `func` a function entry; `cold` a hot/cold split fragment (gcc `foo.cold`, clang
  `foo.cold.N`, or a non-entry range of a DWARF `DW_AT_ranges` function); `thunk` an import
  thunk `jmp [IAT slot]` (always size 6); `other` an untyped code symbol that no direct call
  targets (`__CTOR_LIST__`, `___DTOR_LIST__` data inside .text, CFG setjmp labels). Score
  `func` + `cold` (+ `thunk` if the discoverer reports thunks); ignore `other`.
- `name`: the linkage (mangled) name when the debug info has one, else the source name; COFF
  names keep their i386 underscore and stdcall decoration.

Sources, best first, deduplicated by rva:

1. DWARF `DW_TAG_subprogram` with `low_pc/high_pc` or `DW_AT_ranges` (llvm-dwarfdump): exact
   extents. Covers our code and, for llvm-mingw, its CRT, libc++ and libunwind.
2. PDB `S_GPROC32`/`S_LPROC32` (llvm-pdbutil, `-cv` builds): exact extents.
3. PDB `S_PUB32` function publics and COFF symbols with type 0x20 (function), storage class
   external or static, in an executable section: size `-` (library code without debug info,
   mostly the distro gcc's libgcc, libstdc++ and CRT).
4. Untyped external/static COFF code symbols: `func` when some `E8` call targets them
   (assembly functions such as `___chkstk_ms`), else `other`.
5. A byte scan for import thunks that have no symbol (lld leaves kernel32 thunks unnamed in
   DWARF builds): 8-byte aligned `jmp [IAT]` after int3/nop padding, outside every sized
   function, named `dll!import`.

Counts for the current build: 80 binaries, 24,458 rows (median 116, range 36 to 1,529 per
binary); 20,959 func, 192 cold, 3,242 thunk, 65 other; 8,203 func/cold rows have an exact size
(median 78 per binary; every row of our own code is exact).

## Checks

- `python3 -I spotcheck.py <corpus-dir> <name>...` disassembles the stripped binary
  (llvm-objdump linear sweep) and checks that every truth rva is an instruction start and every
  sized row ends on one. On 8 binaries checked: 0 misses except `___DTOR_LIST__` (kind
  `other`, data in .text).
- `truth.py` fails if a stripped copy's executable sections differ from the unstripped ones.

## Third-party PEs (no ground truth)

`fetch-thirdparty.sh` downloads PuTTY 64/32-bit (MIT), 7-Zip's `7zr.exe` (LGPL-2.1), the Python
3.15.2 embeddable `python.exe` + `python315.dll` for amd64 and win32 (PSF-2.0), and SQLite
3.54.1's `sqlite3.dll` x64/x86 (public domain) into `${VMMATE_SCRIPT_CACHE:-~/.cache/vmmate-dev}/funcdisc/thirdparty/`, with
url, sha256, size and licence in its `MANIFEST.tsv`. For a local no-ground-truth run only: never
committed, never redistributed.

## Gaps

- Jump tables: x64 tables from both compilers are 32-bit offsets relative to the table base
  (`lea; movslq; add; jmp`), i386 tables are absolute (`jmp [table + reg*4]`). MSVC-style
  image-base-relative tables (`[rva*4 + base]` with `__ImageBase`) need an MSVC or clang-cl
  build, which this Linux toolchain set cannot link.
- No SEH `__try/__except` (mingw gcc has none); C++ EH on x64 uses SEH unwind with gcc
  personality routines, not MSVC funclets.
- `-cv` truth for our code comes from the PDB; library code there falls back to symbols.
