#!/bin/bash
# Build msi-probe (measurement only, docs/designs/msi-rust.md): structure and decode cost of .msi packages.
# The cab crate keeps its folder reader private; the probe needs it to decode a solid folder once, so this
# copies cab 0.6.0 from the cargo registry into cabp/ (gitignored) and opens four items. Usage:
#   scripts/msi-probe/build.sh && scripts/msi-probe/target/release/msi-probe X.msi [--threads N] [--write DIR]
set -euo pipefail
cd "$(dirname "$0")"
CARGO_REG_SRC="${CARGO_HOME:-$HOME/.cargo}/registry/src"
if [ ! -d cabp ]; then
  src=$(ls -d "$CARGO_REG_SRC"/*/cab-0.6.0 2>/dev/null | head -1)
  if [ -z "$src" ]; then
    # fetch it: a throwaway manifest that depends on cab 0.6.0
    t=$(mktemp -d)
    printf '[package]\nname="f"\nversion="0.0.0"\nedition="2021"\n[dependencies]\ncab="=0.6.0"\n[workspace]\n' > "$t/Cargo.toml"
    mkdir "$t/src" && echo 'fn main(){}' > "$t/src/main.rs"
    cargo fetch --manifest-path "$t/Cargo.toml"
    rm -rf "$t"
    src=$(ls -d "$CARGO_REG_SRC"/*/cab-0.6.0 | head -1)
  fi
  cp -R "$src" cabp
  sed -i '' 's/^    fn read_folder(/    pub fn read_folder(/' cabp/src/cabinet.rs
  sed -i '' 's/^pub(crate) struct FolderReader/pub struct FolderReader/' cabp/src/folder.rs
  sed -i '' 's/^pub use folder::{FolderEntries, FolderEntry};/pub use folder::{FolderEntries, FolderEntry, FolderReader};/' cabp/src/lib.rs
  python3 -I - <<'EOF'
p = "cabp/src/file.rs"
s = open(p).read()
s = s.replace("    pub fn uncompressed_size(&self) -> u32 {",
              "    pub fn offset_in_folder(&self) -> u32 {\n        self.uncompressed_offset\n    }\n\n    pub fn uncompressed_size(&self) -> u32 {", 1)
open(p, "w").write(s)
EOF
fi
CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2} cargo build --release
