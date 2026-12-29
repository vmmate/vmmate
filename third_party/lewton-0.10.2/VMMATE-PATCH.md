# lewton 0.10.2, vmmate patch

Upstream: crates.io lewton 0.10.2 (MIT OR Apache-2.0, `LICENSE` kept), .crate sha256
`777b48df9aaab155475a83a7df3070395ea1ac6902f5cd062b8f2b028075c030`. Applied through
`[patch.crates-io]` in `Cargo.toml` and `crates/vmmate-mci/fuzz/Cargo.toml` (the root `fuzz/`
workspace still builds the registry crate).

Changes:

- `src/audio.rs`: `render_point` and `floor_one_curve_compute_amplitude` use `wrapping_*`
  arithmetic. A hostile floor 1 (Y values above the floor range, or a predicted point outside
  it) made `y0 - off` / `y0 + off` and the room arithmetic overflow, which aborts under
  debug assertions (panic=abort) and wraps in release. Release behaviour is unchanged bit for
  bit; the final clamp to `range - 1` still bounds every value. Found by
  `fuzz/fuzz_targets/media_audio.rs` and again by `crates/vmmate-mci/fuzz` target ogg
  (`render_point` `y0 - off`); regress test `vmmate-mci` `ogg::tests::fz2_lewton_ogg_regress`.
- `Cargo.toml`: dropped the examples, the dev-dependencies and the `async_ogg` feature
  (futures 0.1, tokio-io), none of which vmmate builds.
- `src/lib.rs`: `#![allow(warnings, clippy::all, clippy::pedantic)]`: as a path dependency the crate is no
  longer capped like a registry crate, and the workspace clippy gate runs with `-D warnings`.

Dropped from the crates.io package (none is built by vmmate): `.cargo-ok` and `.cargo_vcs_info.json`
(cargo extraction metadata; upstream commit per the .crate), `.github/workflows/lewton.yml`, `Cargo.lock`,
`cbindgen.toml`, `examples/perf.rs`, `examples/player.rs`. Changed files: `Cargo.toml`, `src/audio.rs`,
`src/lib.rs`; added: this file. Every file is pinned by sha256 in `third_party/lewton-0.10.2.sha256`,
which `scripts/check-licences.py` checks (Cargo.lock has no checksum for a path crate). After an
intended edit, regenerate it with
`(cd third_party/lewton-0.10.2 && git ls-files | sort | xargs sha256sum) > third_party/lewton-0.10.2.sha256`.
