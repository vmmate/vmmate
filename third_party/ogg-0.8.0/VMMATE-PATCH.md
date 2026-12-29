# ogg 0.8.0, vmmate patch

Upstream: crates.io ogg 0.8.0 (BSD-3-Clause, `LICENSE` kept), .crate sha256
`6951b4e8bf21c8193da321bcce9c9dd2e13c858fe078bf9054a288b419ae5d6e`. Applied through
`[patch.crates-io]` in `Cargo.toml` and `crates/vmmate-mci/fuzz/Cargo.toml`.

Changes:

- `src/reading.rs` (`seek_absgp`, the bisection's stop test): `seq_of(&end_pg) - seq_of(&begin_pg)`
  is a `wrapping_sub`. A hostile stream whose page sequence numbers go down made the u32 subtraction
  overflow, which aborts under debug assertions (panic=abort) and wraps in release. Release
  behaviour is unchanged bit for bit. Found by `crates/vmmate-mci/fuzz` target ogg; regress test `vmmate-mci` `ogg::tests::fz2_lewton_ogg_regress`.
- `Cargo.toml`: dropped the `async` feature (tokio-io, futures, bytes) and the dev-dependency
  (rand); dropped `examples/`, `tests/` (async only), `.github/`, `Cargo.lock`,
  `.cargo_vcs_info.json`. Every file is pinned by sha256 in `third_party/ogg-0.8.0.sha256`
  (regenerate as lewton's VMMATE-PATCH.md says).
- `src/lib.rs`: `#![allow(warnings, clippy::all, clippy::pedantic)]`: as a path dependency the crate
  is no longer capped like a registry crate, and the workspace clippy gate runs with `-D warnings`.

Upstream diff of the code change:

```diff
-			if seq_of(&end_pg) - seq_of(&begin_pg) <= 1 {
+			if seq_of(&end_pg).wrapping_sub(seq_of(&begin_pg)) <= 1 {
```
