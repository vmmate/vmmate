//! The host-side Authenticode check of a Windows installer.
//!
//! The controller fetches an installer against its sha256 pin (crates/vmmate fetch.rs). When the
//! publisher ships a new file at the same URL, the pin no longer matches; for a pin that names its
//! publisher, the file is still accepted when its Authenticode signature holds up here, on the
//! Mac, before anything runs. Never Wine's WinVerifyTrust (under Wine the chain policy
//! alone lets an unknown issuer pass).
//!
//! Checked, in order ([`verify`], portable, tested on any host):
//! 1. the PE file has one certificate table, its last bytes: nothing after it, and inside it only
//!    zero padding after the PKCS#7 value (CVE-2013-3900);
//! 2. the SignedData's SpcIndirectDataContent names a PE image and its digest (SHA-256/384/512)
//!    is the file's image digest ([`pe::digest`]);
//! 3. the one signer's signed attributes: content type SpcIndirectData, message digest of that
//!    content, and the RSA signature over them by the signer's certificate;
//! 4. that certificate's subject, without its CN and serialNumber, is exactly the publisher's
//!    pinned subject (C, ST, L and O for Valve: the subject is pinned, not a key, so the publisher
//!    can renew its certificate, but a same-named company elsewhere does not match), and the
//!    certificate allows code signing;
//! 5. a timestamp: a PKCS#9 countersignature or an RFC 3161 token over the signer's signature,
//!    signed by a certificate that allows time stamping; its time lies inside the signing
//!    certificate's validity, not in the future, and not before the pin's floor
//!    ([`Policy::signed_after`]: an older file of the publisher's, or one signed before the
//!    pinned installer, cannot stand in for it). Signing certificates expire (SteamSetup.exe's
//!    on 2024-10-09); the timestamp is what keeps an older signature valid;
//! 6. each chain as far as the file's own certificates reach, every link's signature checked.
//!
//! Then [`trust::evaluate`] (macOS only) validates both chains in the system trust store with
//! SecTrust at the timestamp's time: the code-signing policy for the signer, the time-stamping
//! policy for the timestamp.
//!
//! Prior art: Microsoft's Authenticode PE specification (image digest ranges, WIN_CERTIFICATE),
//! RFC 2315/5652 (SignedData), RFC 3161 (time-stamp tokens), osslsigncode and the Go and Rust
//! `authenticode` parsers (linear image digest), CVE-2013-3900 (data hidden in the certificate
//! table, EnableCertPaddingCheck). Our approach: strict DER, linear digest over every byte but the
//! three excluded ranges, one signer and one certificate entry only, SHA-1 refused, the platform
//! trust store (not a bundled root list) for the anchors.

pub mod cms;
pub mod der;
pub mod pe;
mod time;
pub mod trust;
pub mod x509;

#[cfg(test)]
mod tests;

use std::fmt;

use vmmate_crypto::hash::Alg;

use crate::x509::Cert;

/// Why a file's signature was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    NotPe,
    NotSigned,
    /// Bytes after the certificate table, a second certificate, or non-zero padding.
    DataAfterCertificateTable,
    Malformed(&'static str),
    Unsupported(&'static str),
    /// A digest the signature covers does not match the file.
    DigestMismatch,
    BadSignature,
    /// The signer is not the publisher: its subject (without CN and serialNumber), as found.
    Publisher(String),
    NotCodeSigning,
    NoTimestamp,
    /// The timestamp's time is outside the signer's validity, or in the future.
    Time(&'static str),
    /// A certificate's issuer is not among the file's certificates and not in the trust store.
    Chain(&'static str),
    /// The trust store refused a chain (or is not there: not macOS).
    Trust(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotPe => write!(f, "not a Windows program (PE file)"),
            Error::NotSigned => write!(f, "the file has no Authenticode signature"),
            Error::DataAfterCertificateTable => {
                write!(f, "the file has data after its signature")
            }
            Error::Malformed(w) => write!(f, "malformed signature: {w}"),
            Error::Unsupported(w) => write!(f, "unsupported signature: {w}"),
            Error::DigestMismatch => write!(f, "the signature does not match the file's contents"),
            Error::BadSignature => write!(f, "a signature does not verify"),
            Error::Publisher(s) => write!(f, "signed by \"{s}\", not the publisher"),
            Error::NotCodeSigning => write!(f, "the signing certificate is not for code signing"),
            Error::NoTimestamp => write!(f, "the signature has no timestamp"),
            Error::Time(w) => write!(f, "timestamp: {w}"),
            Error::Chain(w) => write!(f, "certificate chain: {w}"),
            Error::Trust(w) => write!(f, "not trusted by macOS: {w}"),
        }
    }
}

impl std::error::Error for Error {}

/// Object identifiers (DER content octets).
pub mod oid {
    pub const SIGNED_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
    pub const DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
    pub const CONTENT_TYPE: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03];
    pub const MESSAGE_DIGEST: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];
    pub const SIGNING_TIME: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x05];
    pub const COUNTERSIGNATURE: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x06];
    /// id-ct-TSTInfo 1.2.840.113549.1.9.16.1.4
    pub const TST_INFO: &[u8] = &[
        0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x10, 0x01, 0x04,
    ];
    /// SPC_INDIRECT_DATA_OBJID 1.3.6.1.4.1.311.2.1.4
    pub const SPC_INDIRECT_DATA: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x04];
    /// SPC_PE_IMAGE_DATAOBJ 1.3.6.1.4.1.311.2.1.15
    pub const SPC_PE_IMAGE_DATA: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x01, 0x0f];
    /// szOID_RFC3161_counterSign 1.3.6.1.4.1.311.3.3.1
    pub const RFC3161_TIMESTAMP: &[u8] =
        &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x03, 0x03, 0x01];
    pub const SHA1: &[u8] = &[0x2b, 0x0e, 0x03, 0x02, 0x1a];
    pub const SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
    pub const SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
    pub const SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];
    pub const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
    pub const SHA256_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
    pub const SHA384_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
    pub const SHA512_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
    /// id-at-commonName 2.5.4.3, -serialNumber 2.5.4.5, -countryName 2.5.4.6,
    /// -localityName 2.5.4.7, -stateOrProvinceName 2.5.4.8, -organizationName 2.5.4.10
    pub const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
    pub const SERIAL_NUMBER: &[u8] = &[0x55, 0x04, 0x05];
    pub const COUNTRY: &[u8] = &[0x55, 0x04, 0x06];
    pub const LOCALITY: &[u8] = &[0x55, 0x04, 0x07];
    pub const STATE: &[u8] = &[0x55, 0x04, 0x08];
    pub const ORGANIZATION: &[u8] = &[0x55, 0x04, 0x0a];
    /// id-ce-extKeyUsage 2.5.29.37
    pub const EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
    /// id-kp-codeSigning 1.3.6.1.5.5.7.3.3
    pub const CODE_SIGNING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03];
    /// id-kp-timeStamping 1.3.6.1.5.5.7.3.8
    pub const TIME_STAMPING: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x08];
}

/// A publisher's signing identity: what its certificate subject must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subject {
    /// The subject's attributes other than CN and serialNumber, exactly these and no others
    /// (each type at most once): (attribute type OID, value).
    pub attrs: &'static [(&'static [u8], &'static str)],
}

/// Valve's code-signing subject (C=US, ST=Washington, L=Bellevue, O=Valve Corp., on the
/// certificate of SteamSetup.exe signed 2024-05-20).
pub const VALVE: Subject = Subject {
    attrs: &[
        (oid::COUNTRY, "US"),
        (oid::STATE, "Washington"),
        (oid::LOCALITY, "Bellevue"),
        (oid::ORGANIZATION, "Valve Corp."),
    ],
};

/// What the signature must show.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub subject: Subject,
    /// The earliest acceptable timestamp, seconds since 1970 UTC: the pinned file's own.
    pub signed_after: i64,
    /// Now, seconds since 1970 UTC: a timestamp may not be later.
    pub now: i64,
}

/// A signature that passed [`verify`]; [`trust::evaluate`] still has to accept its chains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The signer's subject O.
    pub publisher: String,
    /// The image digest's algorithm.
    pub digest: &'static str,
    /// The timestamp's time, seconds since 1970 UTC.
    pub signed_at: i64,
    /// The signer's certificate first, then its issuers as far as the file holds them (DER).
    pub signer_chain: Vec<Vec<u8>>,
    /// The same for the timestamp's certificate.
    pub timestamp_chain: Vec<Vec<u8>>,
}

/// Leeway for a time-stamping server's clock ahead of this Mac's.
const CLOCK_SKEW_S: i64 = 300;

/// An attribute type's short name in messages.
fn attr_name(t: &[u8]) -> String {
    match t {
        oid::COUNTRY => "C".into(),
        oid::STATE => "ST".into(),
        oid::LOCALITY => "L".into(),
        oid::ORGANIZATION => "O".into(),
        _ => format!("OID {t:02x?}"),
    }
}

fn alg_name(a: Alg) -> &'static str {
    match a {
        Alg::Sha256 => "sha256",
        Alg::Sha384 => "sha384",
        Alg::Sha512 => "sha512",
        Alg::Sha1 => "sha1",
        Alg::Md5 => "md5",
    }
}

/// `leaf` and its issuers among `pool`, each link's signature checked, up to a self-issued
/// certificate or the first issuer the file does not hold (the trust store supplies the rest).
fn chain<'a>(leaf: &Cert<'a>, pool: &[&Cert<'a>]) -> Result<Vec<Vec<u8>>, Error> {
    let mut out = vec![leaf.raw.to_vec()];
    let mut cur = leaf.clone();
    for _ in 0..8 {
        if cur.issuer == cur.subject {
            return Ok(out);
        }
        let mut next = None;
        for c in pool.iter().filter(|c| c.subject == cur.issuer) {
            if cur.signed_by(c).is_ok() {
                next = Some((*c).clone());
                break;
            }
        }
        let Some(n) = next else {
            if out.len() == 1 {
                return Err(Error::Chain("the signer's issuer is not in the file"));
            }
            return Ok(out);
        };
        if out.iter().any(|r| r.as_slice() == n.raw) {
            return Ok(out);
        }
        out.push(n.raw.to_vec());
        cur = n;
    }
    Err(Error::Chain("too long"))
}

/// A timestamp over the signer's signature.
struct Stamp {
    at: i64,
    chain: Vec<Vec<u8>>,
    /// Its certificate's validity.
    valid: (i64, i64),
}

/// The timestamp over `sd`'s signer's signature.
fn timestamp(sd: &cms::SignedData<'_>) -> Result<Stamp, Error> {
    let s = &sd.signer;
    if let Some(v) = s.unsigned(oid::RFC3161_TIMESTAMP)? {
        let token = cms::signed_data(v)?;
        if token.content_type != oid::TST_INFO {
            return Err(Error::Malformed("timestamp token content"));
        }
        let tst = token
            .content
            .expect(der::OCTET_STRING, "timestamp token content")?
            .body;
        let tsa = token.signer.cert(&token.certs)?;
        token.signer.check(tsa, Some(oid::TST_INFO), tst)?;
        let (alg, imprint, at) = cms::tst_info(tst)?;
        let want = vmmate_crypto::hash::Hasher::digest(alg, s.signature);
        if imprint != &want[..alg.output_len()] {
            return Err(Error::DigestMismatch);
        }
        if !tsa.allows(oid::TIME_STAMPING) {
            return Err(Error::Time(
                "the timestamp's certificate is not for time stamping",
            ));
        }
        let pool: Vec<&Cert<'_>> = token.certs.iter().chain(&sd.certs).collect();
        return Ok(Stamp {
            at,
            chain: chain(tsa, &pool)?,
            valid: (tsa.not_before, tsa.not_after),
        });
    }
    if let Some(v) = s.unsigned(oid::COUNTERSIGNATURE)? {
        let cs = cms::SignerInfo::parse(v)?;
        let tsa = cs.cert(&sd.certs)?;
        let at = cs
            .check(tsa, None, s.signature)?
            .ok_or(Error::Time("the countersignature has no signing time"))?;
        if !tsa.allows(oid::TIME_STAMPING) {
            return Err(Error::Time(
                "the timestamp's certificate is not for time stamping",
            ));
        }
        let pool: Vec<&Cert<'_>> = sd.certs.iter().collect();
        return Ok(Stamp {
            at,
            chain: chain(tsa, &pool)?,
            valid: (tsa.not_before, tsa.not_after),
        });
    }
    Err(Error::NoTimestamp)
}

/// Checks `file`'s Authenticode signature against `policy` (module docs, steps 1-6).
pub fn verify(file: &[u8], policy: &Policy) -> Result<Verified, Error> {
    let layout = pe::layout(file)?;
    let blob = pe::signature(file, &layout)?;
    verify_signature(blob, policy, &|alg, want| {
        pe::digest(file, &layout, alg) == want
    })
}

/// Steps 2-6 on the PKCS#7 value `blob`; `image_matches(alg, digest)`: the signed image digest
/// is the file's.
fn verify_signature(
    blob: &[u8],
    policy: &Policy,
    image_matches: &dyn Fn(Alg, &[u8]) -> bool,
) -> Result<Verified, Error> {
    let sd = cms::signed_data(der::single(blob, der::SEQUENCE, "ContentInfo")?)?;
    if sd.content_type != oid::SPC_INDIRECT_DATA {
        return Err(Error::Malformed("not Authenticode content"));
    }
    // SpcIndirectDataContent ::= SEQUENCE { data SpcAttributeTypeAndOptionalValue,
    //                                       messageDigest DigestInfo }
    let spc = sd.content.expect(der::SEQUENCE, "SpcIndirectDataContent")?;
    let mut r = spc.reader();
    let mut data = r.expect(der::SEQUENCE, "SpcIndirectDataContent")?.reader();
    if data.expect(der::OID, "SpcIndirectDataContent")?.body != oid::SPC_PE_IMAGE_DATA {
        return Err(Error::Malformed("not a PE image signature"));
    }
    let mut di = r.expect(der::SEQUENCE, "image digest")?.reader();
    r.end("SpcIndirectDataContent")?;
    let alg = cms::digest_alg(&di.next("image digest")?)?;
    let want = di.expect(der::OCTET_STRING, "image digest")?.body;
    di.end("image digest")?;
    if !image_matches(alg, want) {
        return Err(Error::DigestMismatch);
    }
    // the signer signed this content (Authenticode: the digest of the SEQUENCE's contents)
    let leaf = sd.signer.cert(&sd.certs)?;
    sd.signer
        .check(leaf, Some(oid::SPC_INDIRECT_DATA), spc.body)?;
    let mut attrs = leaf.subject_attrs()?;
    attrs.retain(|(t, _)| *t != oid::COMMON_NAME && *t != oid::SERIAL_NUMBER);
    let same = attrs.len() == policy.subject.attrs.len()
        && policy
            .subject
            .attrs
            .iter()
            .all(|(t, v)| attrs.iter().filter(|(at, av)| at == t && av == v).count() == 1);
    if !same {
        return Err(Error::Publisher(
            attrs
                .iter()
                .map(|(t, v)| format!("{}={v}", attr_name(t)))
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }
    let o = leaf.subject_values(oid::ORGANIZATION)?;
    if !leaf.allows(oid::CODE_SIGNING) {
        return Err(Error::NotCodeSigning);
    }
    let Stamp {
        at: signed_at,
        chain: timestamp_chain,
        valid: (ts_from, ts_to),
    } = timestamp(&sd)?;
    if signed_at > policy.now + CLOCK_SKEW_S {
        return Err(Error::Time("later than now"));
    }
    if signed_at < policy.signed_after {
        return Err(Error::Time("signed before the pinned installer"));
    }
    if !(leaf.not_before..=leaf.not_after).contains(&signed_at) {
        return Err(Error::Time("outside the signing certificate's validity"));
    }
    if !(ts_from..=ts_to).contains(&signed_at) {
        return Err(Error::Time("outside the timestamp certificate's validity"));
    }
    let pool: Vec<&Cert<'_>> = sd.certs.iter().collect();
    Ok(Verified {
        publisher: o.first().cloned().unwrap_or_default(),
        digest: alg_name(alg),
        signed_at,
        signer_chain: chain(leaf, &pool)?,
        timestamp_chain,
    })
}
