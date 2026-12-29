#!/usr/bin/env python3 -I
"""Build self-signed Authenticode PKCS#7 test fixtures in crates/vmmate-authenticode/src/testdata/.

  scripts/gen-authenticode-fixture.py             -> selfsigned-pkcs7.der (PKCS#9 countersignature)
  scripts/gen-authenticode-fixture.py --rfc3161   -> selfsigned-rfc3161.der and
                                                     selfsigned-rfc3161-other.der (RFC 3161 tokens)

Builds Authenticode PKCS#7 ContentInfo/SignedData fixtures from scratch in DER
using Python's standard library and the `openssl` CLI (for RSA-2048 key
generation and PKCS#1 v1.5 SHA-256 signing). All private keys live only in a
TemporaryDirectory and are never written elsewhere or printed.

Structure:
- SpcIndirectDataContent with SPC_PE_IMAGE_DATA and SHA-256 of a fixed string
- Signer chain: leaf <- code-signing CA <- self-signed root (all RSA-2048 SHA-256)
  - leaf subject: C=ES, ST=Testland, L=Sampleton, O=VMMate Test Publisher,
    CN=VMMate Test Publisher
  - leaf EKU: codeSigning only; validity 2023-10-01..2024-10-09
- Default mode: PKCS#9 countersignature (unsigned attribute) at 2024-05-20 21:59:32 UTC
- `--rfc3161` mode: unsigned attribute 1.3.6.1.4.1.311.3.3.1 holding a ContentInfo/SignedData v3
  RFC 3161 timestamp token (TSTInfo v1, GeneralizedTime 20240520215932Z, TSA + TSA CA certs),
  generated from one set of fresh keys:
  - selfsigned-rfc3161.der: messageImprint is SHA-256 of the signer's signature
  - selfsigned-rfc3161-other.der: messageImprint is SHA-256 of b"another signature"
- Timestamp chain: TSA leaf <- time-stamping CA <- same self-signed root
  - TSA leaf EKU: critical timeStamping only; validity 2023-10-01..2025-10-01
- CAs valid 2020-01-01..2040-01-01 with basicConstraints, keyUsage, SKI, AKI
- Zero-padded to a multiple of 8 bytes as a PE WIN_CERTIFICATE entry.
"""

import hashlib
import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TESTDATA = os.path.join(ROOT, "crates/vmmate-authenticode/src/testdata")
OUT = os.path.join(TESTDATA, "selfsigned-pkcs7.der")
OUT_RFC3161 = os.path.join(TESTDATA, "selfsigned-rfc3161.der")
OUT_RFC3161_OTHER = os.path.join(TESTDATA, "selfsigned-rfc3161-other.der")

IMAGE_CONTENT = b"vmmate authenticode test fixture image"
OTHER_SIGNATURE = b"another signature"

# Object identifiers
OID_SIGNED_DATA = "1.2.840.113549.1.7.2"
OID_DATA = "1.2.840.113549.1.7.1"
OID_CONTENT_TYPE = "1.2.840.113549.1.9.3"
OID_MESSAGE_DIGEST = "1.2.840.113549.1.9.4"
OID_SIGNING_TIME = "1.2.840.113549.1.9.5"
OID_COUNTERSIGNATURE = "1.2.840.113549.1.9.6"
OID_TST_INFO = "1.2.840.113549.1.9.16.1.4"
OID_SPC_INDIRECT_DATA = "1.3.6.1.4.1.311.2.1.4"
OID_SPC_PE_IMAGE_DATA = "1.3.6.1.4.1.311.2.1.15"
OID_RFC3161_TIMESTAMP = "1.3.6.1.4.1.311.3.3.1"
OID_TSA_POLICY = "1.3.6.1.4.1.32473.1.1"
OID_SHA256 = "2.16.840.1.101.3.4.2.1"
OID_RSA = "1.2.840.113549.1.1.1"
OID_SHA256_RSA = "1.2.840.113549.1.1.11"

OID_CN = "2.5.4.3"
OID_C = "2.5.4.6"
OID_L = "2.5.4.7"
OID_ST = "2.5.4.8"
OID_O = "2.5.4.10"

OID_SKI = "2.5.29.14"
OID_KEY_USAGE = "2.5.29.15"
OID_BASIC_CONSTRAINTS = "2.5.29.19"
OID_AKI = "2.5.29.35"
OID_EKU = "2.5.29.37"
OID_CODE_SIGNING = "1.3.6.1.5.5.7.3.3"
OID_TIME_STAMPING = "1.3.6.1.5.5.7.3.8"

# DER tags
TAG_BOOL = 0x01
TAG_INT = 0x02
TAG_BIT_STRING = 0x03
TAG_OCTET_STRING = 0x04
TAG_NULL = 0x05
TAG_OID = 0x06
TAG_UTF8_STRING = 0x0C
TAG_PRINTABLE_STRING = 0x13
TAG_UTC_TIME = 0x17
TAG_GENERALIZED_TIME = 0x18
TAG_SEQUENCE = 0x30
TAG_SET = 0x31


def der_len(n: int) -> bytes:
    if n < 0x80:
        return bytes([n])
    raw = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return bytes([0x80 | len(raw)]) + raw


def der_tlv(tag: int, body: bytes) -> bytes:
    return bytes([tag]) + der_len(len(body)) + body


def der_bool(v: bool) -> bytes:
    return der_tlv(TAG_BOOL, b"\xff" if v else b"\x00")


def der_int(n: int) -> bytes:
    assert n >= 0
    if n == 0:
        return der_tlv(TAG_INT, b"\x00")
    raw = n.to_bytes((n.bit_length() + 7) // 8, "big")
    if raw[0] & 0x80:
        raw = b"\x00" + raw
    return der_tlv(TAG_INT, raw)


def der_bit_string(data: bytes, unused: int = 0) -> bytes:
    return der_tlv(TAG_BIT_STRING, bytes([unused]) + data)


def der_octet_string(data: bytes) -> bytes:
    return der_tlv(TAG_OCTET_STRING, data)


def der_null() -> bytes:
    return der_tlv(TAG_NULL, b"")


def der_oid(dotted: str) -> bytes:
    arcs = [int(x) for x in dotted.split(".")]
    assert len(arcs) >= 2
    out = bytearray([40 * arcs[0] + arcs[1]])
    for v in arcs[2:]:
        if v == 0:
            out.append(0)
            continue
        chunks = []
        while v > 0:
            chunks.append(v & 0x7F)
            v >>= 7
        chunks.reverse()
        for b in chunks[:-1]:
            out.append(0x80 | b)
        out.append(chunks[-1])
    return der_tlv(TAG_OID, bytes(out))


def der_seq(*items: bytes) -> bytes:
    return der_tlv(TAG_SEQUENCE, b"".join(items))


def der_set(*items: bytes) -> bytes:
    return der_tlv(TAG_SET, b"".join(sorted(items)))


def der_ctx(n: int, body: bytes, constructed: bool = True) -> bytes:
    return der_tlv((0xA0 if constructed else 0x80) | n, body)


def der_utctime(s: str) -> bytes:
    return der_tlv(TAG_UTC_TIME, s.encode("ascii"))


def der_gentime(s: str) -> bytes:
    return der_tlv(TAG_GENERALIZED_TIME, s.encode("ascii"))


def der_alg_id(oid_str: str) -> bytes:
    return der_seq(der_oid(oid_str), der_null())


def der_name(rdns: list[tuple[str, str]]) -> bytes:
    """Encode an X.509 Name (RDNSequence) preserving attribute order."""
    out = []
    for oid_str, val in rdns:
        if oid_str == OID_C:
            s = der_tlv(TAG_PRINTABLE_STRING, val.encode("ascii"))
        else:
            s = der_tlv(TAG_UTF8_STRING, val.encode("utf-8"))
        out.append(der_set(der_seq(der_oid(oid_str), s)))
    return der_seq(*out)


def der_ext(oid_str: str, value: bytes, critical: bool = False) -> bytes:
    if critical:
        return der_seq(der_oid(oid_str), der_bool(True), der_octet_string(value))
    return der_seq(der_oid(oid_str), der_octet_string(value))


def der_parse_tlv(buf: bytes, pos: int = 0) -> tuple[int, bytes, int]:
    tag = buf[pos]
    pos += 1
    l0 = buf[pos]
    pos += 1
    if l0 < 0x80:
        length = l0
    else:
        n = l0 & 0x7F
        length = int.from_bytes(buf[pos : pos + n], "big")
        pos += n
    return tag, buf[pos : pos + length], pos + length


def spki_key_identifier(spki_der: bytes) -> bytes:
    """RFC 5280 §4.2.1.2 method 1: SHA-1 of the subjectPublicKey BIT STRING content."""
    tag, body, end = der_parse_tlv(spki_der, 0)
    assert tag == TAG_SEQUENCE and end == len(spki_der)
    _, _, next_pos = der_parse_tlv(body, 0)
    btag, bit_body, bend = der_parse_tlv(body, next_pos)
    assert btag == TAG_BIT_STRING and bend == len(body) and bit_body[0] == 0
    return hashlib.sha1(bit_body[1:]).digest()


def gen_rsa_key(tmp: str, name: str, bits: int = 2048) -> tuple[str, bytes, bytes]:
    """Generate an RSA key in `tmp`, returning (key_path, spki_der, ski_bytes)."""
    key_path = os.path.join(tmp, f"{name}.key.pem")
    subprocess.run(
        [
            "openssl",
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            f"rsa_keygen_bits:{bits}",
            "-out",
            key_path,
        ],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    spki = subprocess.run(
        ["openssl", "pkey", "-in", key_path, "-pubout", "-outform", "DER"],
        check=True,
        capture_output=True,
    ).stdout
    return key_path, spki, spki_key_identifier(spki)


def rsa_sign_sha256(key_path: str, data: bytes) -> bytes:
    """Sign `data` with RSASSA-PKCS1-v1_5 SHA-256 via openssl."""
    return subprocess.run(
        ["openssl", "dgst", "-sha256", "-sign", key_path],
        input=data,
        check=True,
        capture_output=True,
    ).stdout


def build_cert(
    *,
    serial: int,
    issuer_name: bytes,
    subject_name: bytes,
    not_before: str,
    not_after: str,
    spki: bytes,
    extensions: list[bytes],
    issuer_key_path: str,
) -> bytes:
    """Build a DER X.509 v3 certificate signed with sha256WithRSAEncryption."""
    tbs = der_seq(
        der_ctx(0, der_int(2)),  # version v3 (2)
        der_int(serial),
        der_alg_id(OID_SHA256_RSA),
        issuer_name,
        der_seq(der_utctime(not_before), der_utctime(not_after)),
        subject_name,
        spki,
        der_ctx(3, der_seq(*extensions)),
    )
    sig = rsa_sign_sha256(issuer_key_path, tbs)
    assert len(sig) >= 256
    return der_seq(tbs, der_alg_id(OID_SHA256_RSA), der_bit_string(sig))


def der_attribute(oid_str: str, value: bytes) -> bytes:
    return der_seq(der_oid(oid_str), der_set(value))


def build_signed_attrs(attrs: list[bytes]) -> tuple[bytes, bytes]:
    """Return (implicit [0] encoding for SignerInfo, SET encoding for signing)."""
    sorted_body = b"".join(sorted(attrs))
    return der_ctx(0, sorted_body), der_tlv(TAG_SET, sorted_body)


def build_pki(tmp: str) -> dict:
    # 5 RSA-2048 keys (all ephemeral inside tmp)
    root_key, root_spki, root_ski = gen_rsa_key(tmp, "root")
    cs_ca_key, cs_ca_spki, cs_ca_ski = gen_rsa_key(tmp, "cs-ca")
    ts_ca_key, ts_ca_spki, ts_ca_ski = gen_rsa_key(tmp, "ts-ca")
    leaf_key, leaf_spki, leaf_ski = gen_rsa_key(tmp, "leaf")
    tsa_key, tsa_spki, tsa_ski = gen_rsa_key(tmp, "tsa")

    root_name = der_name(
        [
            (OID_C, "ES"),
            (OID_O, "VMMate Test PKI"),
            (OID_CN, "VMMate Test Root CA"),
        ]
    )
    cs_ca_name = der_name(
        [
            (OID_C, "ES"),
            (OID_O, "VMMate Test PKI"),
            (OID_CN, "VMMate Test Code Signing CA"),
        ]
    )
    ts_ca_name = der_name(
        [
            (OID_C, "ES"),
            (OID_O, "VMMate Test PKI"),
            (OID_CN, "VMMate Test Time Stamping CA"),
        ]
    )
    leaf_name = der_name(
        [
            (OID_C, "ES"),
            (OID_ST, "Testland"),
            (OID_L, "Sampleton"),
            (OID_O, "VMMate Test Publisher"),
            (OID_CN, "VMMate Test Publisher"),
        ]
    )
    tsa_name = der_name(
        [
            (OID_C, "ES"),
            (OID_O, "VMMate Test PKI"),
            (OID_CN, "VMMate Test TSA"),
        ]
    )

    # KeyUsage bit strings (DER trims trailing zero bits)
    ku_ca = der_bit_string(b"\x06", unused=1)   # keyCertSign (5) | cRLSign (6)
    ku_leaf = der_bit_string(b"\x80", unused=7)  # digitalSignature (0)

    root_cert = build_cert(
        serial=0x1001,
        issuer_name=root_name,
        subject_name=root_name,
        not_before="200101000000Z",
        not_after="400101000000Z",
        spki=root_spki,
        extensions=[
            der_ext(OID_BASIC_CONSTRAINTS, der_seq(der_bool(True)), critical=True),
            der_ext(OID_KEY_USAGE, ku_ca, critical=True),
            der_ext(OID_SKI, der_octet_string(root_ski)),
            der_ext(OID_AKI, der_seq(der_ctx(0, root_ski, constructed=False))),
        ],
        issuer_key_path=root_key,
    )

    cs_ca_cert = build_cert(
        serial=0x1002,
        issuer_name=root_name,
        subject_name=cs_ca_name,
        not_before="200101000000Z",
        not_after="400101000000Z",
        spki=cs_ca_spki,
        extensions=[
            der_ext(OID_BASIC_CONSTRAINTS, der_seq(der_bool(True), der_int(0)), critical=True),
            der_ext(OID_KEY_USAGE, ku_ca, critical=True),
            der_ext(OID_EKU, der_seq(der_oid(OID_CODE_SIGNING))),
            der_ext(OID_SKI, der_octet_string(cs_ca_ski)),
            der_ext(OID_AKI, der_seq(der_ctx(0, root_ski, constructed=False))),
        ],
        issuer_key_path=root_key,
    )

    ts_ca_cert = build_cert(
        serial=0x1003,
        issuer_name=root_name,
        subject_name=ts_ca_name,
        not_before="200101000000Z",
        not_after="400101000000Z",
        spki=ts_ca_spki,
        extensions=[
            der_ext(OID_BASIC_CONSTRAINTS, der_seq(der_bool(True), der_int(0)), critical=True),
            der_ext(OID_KEY_USAGE, ku_ca, critical=True),
            der_ext(OID_EKU, der_seq(der_oid(OID_TIME_STAMPING))),
            der_ext(OID_SKI, der_octet_string(ts_ca_ski)),
            der_ext(OID_AKI, der_seq(der_ctx(0, root_ski, constructed=False))),
        ],
        issuer_key_path=root_key,
    )

    leaf_serial = 0x1004
    leaf_cert = build_cert(
        serial=leaf_serial,
        issuer_name=cs_ca_name,
        subject_name=leaf_name,
        not_before="231001000000Z",
        not_after="241009235959Z",
        spki=leaf_spki,
        extensions=[
            der_ext(OID_BASIC_CONSTRAINTS, der_seq(), critical=True),
            der_ext(OID_KEY_USAGE, ku_leaf, critical=True),
            der_ext(OID_EKU, der_seq(der_oid(OID_CODE_SIGNING))),
            der_ext(OID_SKI, der_octet_string(leaf_ski)),
            der_ext(OID_AKI, der_seq(der_ctx(0, cs_ca_ski, constructed=False))),
        ],
        issuer_key_path=cs_ca_key,
    )

    tsa_serial = 0x1005
    tsa_cert = build_cert(
        serial=tsa_serial,
        issuer_name=ts_ca_name,
        subject_name=tsa_name,
        not_before="231001000000Z",
        not_after="251001235959Z",
        spki=tsa_spki,
        extensions=[
            der_ext(OID_BASIC_CONSTRAINTS, der_seq(), critical=True),
            der_ext(OID_KEY_USAGE, ku_leaf, critical=True),
            # RFC 3161 §2.3 & Apple time-stamping policy require critical EKU
            der_ext(OID_EKU, der_seq(der_oid(OID_TIME_STAMPING)), critical=True),
            der_ext(OID_SKI, der_octet_string(tsa_ski)),
            der_ext(OID_AKI, der_seq(der_ctx(0, ts_ca_ski, constructed=False))),
        ],
        issuer_key_path=ts_ca_key,
    )

    return {
        "leaf_key": leaf_key,
        "tsa_key": tsa_key,
        "cs_ca_name": cs_ca_name,
        "ts_ca_name": ts_ca_name,
        "leaf_serial": leaf_serial,
        "tsa_serial": tsa_serial,
        "root_cert": root_cert,
        "cs_ca_cert": cs_ca_cert,
        "ts_ca_cert": ts_ca_cert,
        "leaf_cert": leaf_cert,
        "tsa_cert": tsa_cert,
    }


def build_fixture(timestamp: str = "countersign", *, pki: dict | None = None) -> bytes:
    if pki is None:
        with tempfile.TemporaryDirectory(prefix="vmmate-authenticode-") as tmp:
            return build_fixture(timestamp, pki=build_pki(tmp))

    # SpcIndirectDataContent ::= SEQUENCE { data, messageDigest }
    spc_pe_image_data = der_seq(
        der_bit_string(b""),
        der_ctx(0, der_ctx(2, der_ctx(0, b"", constructed=False))),
    )
    spc_data = der_seq(der_oid(OID_SPC_PE_IMAGE_DATA), spc_pe_image_data)
    image_digest = hashlib.sha256(IMAGE_CONTENT).digest()
    digest_info = der_seq(der_alg_id(OID_SHA256), der_octet_string(image_digest))
    # Authenticode rule: messageDigest covers the SpcIndirectDataContent SEQUENCE's contents
    spc_body = spc_data + digest_info
    spc_content = der_tlv(TAG_SEQUENCE, spc_body)

    # Main SignerInfo authenticated attributes
    signer_attrs_implicit, signer_attrs_set = build_signed_attrs(
        [
            der_attribute(OID_CONTENT_TYPE, der_oid(OID_SPC_INDIRECT_DATA)),
            der_attribute(OID_MESSAGE_DIGEST, der_octet_string(hashlib.sha256(spc_body).digest())),
        ]
    )
    signer_sig = rsa_sign_sha256(pki["leaf_key"], signer_attrs_set)
    assert len(signer_sig) >= 256

    if timestamp == "countersign":
        # PKCS#9 countersignature (unsigned attribute) over signer_sig at 2024-05-20 21:59:32 UTC
        cs_attrs_implicit, cs_attrs_set = build_signed_attrs(
            [
                der_attribute(OID_CONTENT_TYPE, der_oid(OID_DATA)),
                der_attribute(OID_SIGNING_TIME, der_utctime("240520215932Z")),
                der_attribute(
                    OID_MESSAGE_DIGEST,
                    der_octet_string(hashlib.sha256(signer_sig).digest()),
                ),
            ]
        )
        cs_sig = rsa_sign_sha256(pki["tsa_key"], cs_attrs_set)
        assert len(cs_sig) >= 256

        counter_signer_info = der_seq(
            der_int(1),
            der_seq(pki["ts_ca_name"], der_int(pki["tsa_serial"])),
            der_alg_id(OID_SHA256),
            cs_attrs_implicit,
            der_alg_id(OID_RSA),
            der_octet_string(cs_sig),
        )
        unsigned_attrs = der_ctx(1, der_attribute(OID_COUNTERSIGNATURE, counter_signer_info))
        outer_certs = (
            pki["leaf_cert"]
            + pki["cs_ca_cert"]
            + pki["tsa_cert"]
            + pki["ts_ca_cert"]
            + pki["root_cert"]
        )
    elif timestamp in ("rfc3161", "rfc3161-other"):
        imprint_target = signer_sig if timestamp == "rfc3161" else OTHER_SIGNATURE
        tst_info = der_seq(
            der_int(1),
            der_oid(OID_TSA_POLICY),
            der_seq(
                der_alg_id(OID_SHA256),
                der_octet_string(hashlib.sha256(imprint_target).digest()),
            ),
            der_int(0x2001),
            der_gentime("20240520215932Z"),
        )
        tsa_attrs_implicit, tsa_attrs_set = build_signed_attrs(
            [
                der_attribute(OID_CONTENT_TYPE, der_oid(OID_TST_INFO)),
                der_attribute(
                    OID_MESSAGE_DIGEST,
                    der_octet_string(hashlib.sha256(tst_info).digest()),
                ),
            ]
        )
        tsa_sig = rsa_sign_sha256(pki["tsa_key"], tsa_attrs_set)
        assert len(tsa_sig) >= 256

        tsa_signer_info = der_seq(
            der_int(1),
            der_seq(pki["ts_ca_name"], der_int(pki["tsa_serial"])),
            der_alg_id(OID_SHA256),
            tsa_attrs_implicit,
            der_alg_id(OID_RSA),
            der_octet_string(tsa_sig),
        )
        token_sd = der_seq(
            der_int(3),
            der_set(der_alg_id(OID_SHA256)),
            der_seq(der_oid(OID_TST_INFO), der_ctx(0, der_octet_string(tst_info))),
            der_ctx(0, pki["tsa_cert"] + pki["ts_ca_cert"]),
            der_set(tsa_signer_info),
        )
        rfc3161_token = der_seq(der_oid(OID_SIGNED_DATA), der_ctx(0, token_sd))
        unsigned_attrs = der_ctx(1, der_attribute(OID_RFC3161_TIMESTAMP, rfc3161_token))
        outer_certs = pki["leaf_cert"] + pki["cs_ca_cert"] + pki["root_cert"]
    else:
        raise ValueError(f"unknown timestamp mode: {timestamp!r}")

    signer_info = der_seq(
        der_int(1),
        der_seq(pki["cs_ca_name"], der_int(pki["leaf_serial"])),
        der_alg_id(OID_SHA256),
        signer_attrs_implicit,
        der_alg_id(OID_RSA),
        der_octet_string(signer_sig),
        unsigned_attrs,
    )

    # SignedData v1
    signed_data = der_seq(
        der_int(1),
        der_set(der_alg_id(OID_SHA256)),
        der_seq(der_oid(OID_SPC_INDIRECT_DATA), der_ctx(0, spc_content)),
        der_ctx(0, outer_certs),
        der_set(signer_info),
    )

    content_info = der_seq(der_oid(OID_SIGNED_DATA), der_ctx(0, signed_data))

    # Pad with zeros to a multiple of 8 bytes as a PE certificate table entry.
    pad = (-len(content_info)) % 8
    return content_info + (b"\x00" * pad)


def main(argv: list[str]) -> int:
    if not argv:
        os.makedirs(TESTDATA, exist_ok=True)
        with open(OUT, "wb") as f:
            f.write(build_fixture())
        return 0
    if argv == ["--rfc3161"]:
        os.makedirs(TESTDATA, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="vmmate-authenticode-") as tmp:
            pki = build_pki(tmp)
            with open(OUT_RFC3161, "wb") as f:
                f.write(build_fixture("rfc3161", pki=pki))
            with open(OUT_RFC3161_OTHER, "wb") as f:
                f.write(build_fixture("rfc3161-other", pki=pki))
        return 0
    sys.stderr.write("usage: scripts/gen-authenticode-fixture.py [--rfc3161]\n")
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
