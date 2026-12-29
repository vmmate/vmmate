"""Seeds for vmmate-update's fuzz targets (deterministic; no key material: the feed seeds are
signed with the fuzz bodies' stand-in signature, b"fuzz", and the real-key seed carries a dummy
signature that never verifies).

  seeds/gen-update-seeds.py          writes seeds/update_feed/* and seeds/update_zip/*

update_feed: first byte = the body's selector (bits 0-1 part, 2 loopback, 3 may revoke, 4 revoked,
5-7 replay floor in millions of seconds). update_zip: archives of the shape package.sh makes
(`ditto -c -k --sequesterRsrc --keepParent vmmate.app`): one top-level vmmate.app, Unix modes,
stored and deflated files, an executable, a relative link, an AppleDouble entry.
"""
import hashlib
import io
import json
import os
import stat
import sys
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
NOW = 1_792_000_000
FUZZ_KEY_ID = "f022f022f022f022"
RELEASE_KEY = "04" + "4644b1eb4939e1a0c1a6a8d196c3795ca00e8da6da887471af1b8150e4c5a88e8a036e7b5aec553d7f28ca5c460c78b2825795a034b1cc0c485bd568acc3fb31"
SPKI = "3059301306072a8648ce3d020106082a8648ce3d03010703420004"


def write(kind, name, data):
    d = os.path.join(HERE, kind)
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, name), "wb") as f:
        f.write(data)


def payload(url="vmmate-0.2.0.zip", revoked=None, **over):
    p = {
        "format": 1, "product": "vmmate", "channel": "release", "sequence": NOW - 100,
        "issued_at": NOW - 100, "expires_at": NOW + 14 * 86400,
        "release": {
            "version": "0.2.0", "build": 202611011200, "url": url, "size": 176000000,
            "sha256": hashlib.sha256(b"vmmate").hexdigest(), "installed_size": 661000000,
            "bundle_id": "com.oleg.vmmate", "team_id": "FK4W6G9MQH", "min_macos": "27.0",
            "notes": "Fixes.\nFaster.",
        },
    }
    if revoked is not None:
        p["revoked_keys"] = revoked
    p.update(over)
    return json.dumps(p, separators=(",", ":"))


def envelope(pl, key_id=FUZZ_KEY_ID, sig=b"fuzz".hex()):
    return json.dumps({"vmmate_feed": 1, "key_id": key_id, "signature": sig, "payload": pl}).encode()


real_id = hashlib.sha256(bytes.fromhex(RELEASE_KEY)).hexdigest()[:16]
write("update_feed", "real-key", b"\x00" + envelope(payload(), real_id, "3045" + "00" * 69))
write("update_feed", "compatdb", b"\x00" + json.dumps({"vmmate_compatdb": 1, "key_id": real_id, "signature": "00", "payload": "{}"}).encode())
write("update_feed", "signed", b"\x01" + envelope(payload()))
write("update_feed", "signed-revokes", b"\x09" + envelope(payload(revoked=["0123456789abcdef"])))
write("update_feed", "signed-loopback", b"\x05" + envelope(payload("http://127.0.0.1:8080/vmmate-0.2.0.zip")))
write("update_feed", "signed-floor", b"\x21" + envelope(payload(url="https://cdn.vmmate.com/r/vmmate-0.2.0.zip")))
write("update_feed", "urls", b"\x02https://updates.vmmate.com/appcast.json\nvmmate-0.2.0.zip")
write("update_feed", "file-url", b"\x06file:///Users/x/feed/appcast.json\nvmmate.zip")
write("update_feed", "key", b"\x02" + (SPKI + RELEASE_KEY[2:]).encode())
write("update_feed", "versions", b"\x030.2.0 202611011200")


def entry(z, name, mode, data=b"", method=zipfile.ZIP_STORED):
    i = zipfile.ZipInfo(name, (2026, 11, 1, 12, 0, 0))
    i.create_system = 3
    i.external_attr = mode << 16
    i.compress_type = method
    z.writestr(i, data)


def app(extra=None):
    b = io.BytesIO()
    with zipfile.ZipFile(b, "w") as z:
        entry(z, "vmmate.app/", stat.S_IFDIR | 0o755)
        entry(z, "vmmate.app/Contents/", stat.S_IFDIR | 0o755)
        entry(z, "vmmate.app/Contents/Info.plist", stat.S_IFREG | 0o644, b"<plist>" + b"<key>CFBundleVersion</key>" * 20 + b"</plist>", zipfile.ZIP_DEFLATED)
        entry(z, "vmmate.app/Contents/MacOS/", stat.S_IFDIR | 0o755)
        entry(z, "vmmate.app/Contents/MacOS/vmmate", stat.S_IFREG | 0o755, b"\xcf\xfa\xed\xfe" + bytes(range(256)))
        entry(z, "vmmate.app/Contents/Resources/", stat.S_IFDIR | 0o755)
        entry(z, "vmmate.app/Contents/Resources/Info.link", stat.S_IFLNK | 0o755, b"../Info.plist")
        if extra:
            extra(z)
    return b.getvalue()


write("update_zip", "app", app())
write("update_zip", "app-appledouble", app(lambda z: entry(z, "__MACOSX/vmmate.app/._Contents", stat.S_IFREG | 0o644, b"\0\5\x16\7")))
write("update_zip", "app-nested-link", app(lambda z: entry(z, "vmmate.app/Contents/MacOS/tool", stat.S_IFLNK | 0o755, b"vmmate")))
for k in ("update_feed", "update_zip"):
    print(k, sorted(os.listdir(os.path.join(HERE, k))))
