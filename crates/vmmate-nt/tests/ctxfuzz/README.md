# ctxfuzz: context view differential fuzz (K6d)

Run `crates/vmmate-nt/tests/ctxfuzz/ctxfuzz.sh [iterations]` on the Mac (arm64). It extracts Wine's
`context_to_server`/`context_from_server` from the engine's patched Wine tree at run time (default ref10's sources,
read only; arm64ec/0018 is reverse-applied to a copy when present; the extract is never committed), builds the
vmmate-ntmem staticlib and compares both on random contexts of every machine; expect `0 mismatches`. Options are
in the script header. LGPL-2.1-or-later, like vmmate-nt.
