"""The update-signing keys listed in crates/vmmate-update/src/keys.rs, read as text.

scripts/package.sh (feed) and scripts/feed-upload-r2.sh read the keys this way, without building the crate:
every quoted run of hex digits between `pub const <NAME>` and the next `];`, as DER SubjectPublicKeyInfo hex
(a bare 65-byte point gets the P-256 SPKI header). crates/vmmate-update/tests/release_keys.rs runs this file
and fails unless it returns exactly what the compiler sees, in order.

  python3 -I scripts/release/keys_rs.py <keys.rs> [RELEASE_KEYS|REVOKER_KEYS]   one key per line
"""
import re
import sys

SPKI = "3059301306072a8648ce3d020106082a8648ce3d030107034200"


def keys_in(keys_rs, const):
    block = open(keys_rs).read().split(f"pub const {const}", 1)[1].split("];", 1)[0]
    out = []
    for k in (re.sub(r"\s", "", k).lower() for k in re.findall(r'"([0-9a-fA-F\s]+)"', block)):
        out.append(k if k.startswith(SPKI) else SPKI + k)
    return out


if __name__ == "__main__":
    print("\n".join(keys_in(sys.argv[1], sys.argv[2] if len(sys.argv) > 2 else "RELEASE_KEYS")))
