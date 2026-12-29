//! PKCS#7 / CMS SignedData as Authenticode and its timestamps use it (RFC 2315, RFC 5652): one
//! signer, identified by issuer and serial number, with signed attributes whose message digest
//! covers the content and whose DER (as a SET) is what the signer's RSA key signed.

use vmmate_crypto::hash::{Alg, Hasher};

use crate::der::{self, Tlv};
use crate::x509::{self, Cert};
use crate::{Error, oid, time};

pub struct SignedData<'a> {
    pub content_type: &'a [u8],
    /// The value inside `content [0] EXPLICIT`.
    pub content: Tlv<'a>,
    pub certs: Vec<Cert<'a>>,
    pub signer: SignerInfo<'a>,
}

pub struct SignerInfo<'a> {
    issuer: &'a [u8],
    serial: &'a [u8],
    pub digest: Alg,
    signed_attrs: Tlv<'a>,
    /// The signature value (RSA, as many bytes as the key's modulus).
    pub signature: &'a [u8],
    unsigned_attrs: Option<Tlv<'a>>,
}

/// A digest algorithm we accept: SHA-256, -384 or -512 (SHA-1 and MD5 are refused).
pub fn digest_alg(v: &Tlv<'_>) -> Result<Alg, Error> {
    let mut r = v.expect(der::SEQUENCE, "digest algorithm")?.reader();
    let alg = match r.expect(der::OID, "digest algorithm")?.body {
        oid::SHA256 => Alg::Sha256,
        oid::SHA384 => Alg::Sha384,
        oid::SHA512 => Alg::Sha512,
        oid::SHA1 => return Err(Error::Unsupported("SHA-1 digest")),
        _ => return Err(Error::Unsupported("digest algorithm")),
    };
    r.optional(der::NULL, "digest algorithm")?;
    r.end("digest algorithm")?;
    Ok(alg)
}

/// The attributes of a SET OF Attribute: each type at most once, each with exactly one value.
fn attributes<'a>(set: &Tlv<'a>) -> Result<Vec<(&'a [u8], Tlv<'a>)>, Error> {
    let mut out: Vec<(&[u8], Tlv<'_>)> = vec![];
    let mut r = set.reader();
    while !r.is_empty() {
        let mut a = r.expect(der::SEQUENCE, "attribute")?.reader();
        let t = a.expect(der::OID, "attribute")?.body;
        let mut values = a.expect(der::SET, "attribute")?.reader();
        a.end("attribute")?;
        let v = values.next("attribute value")?;
        values.end("attribute with more than one value")?;
        if out.iter().any(|(o, _)| *o == t) {
            return Err(Error::Malformed("attribute repeated"));
        }
        out.push((t, v));
    }
    Ok(out)
}

fn find<'a>(attrs: &[(&[u8], Tlv<'a>)], t: &[u8]) -> Option<Tlv<'a>> {
    attrs.iter().find(|(o, _)| *o == t).map(|(_, v)| *v)
}

impl<'a> SignerInfo<'a> {
    pub fn parse(v: Tlv<'a>) -> Result<SignerInfo<'a>, Error> {
        let mut r = v.expect(der::SEQUENCE, "SignerInfo")?.reader();
        if der::small_int(&r.next("SignerInfo version")?, "SignerInfo version")? != 1 {
            return Err(Error::Unsupported("signer identified by key id"));
        }
        let mut sid = r.expect(der::SEQUENCE, "SignerInfo issuer")?.reader();
        let issuer = sid.expect(der::SEQUENCE, "SignerInfo issuer")?.raw;
        let serial = sid.expect(der::INTEGER, "SignerInfo serial")?.body;
        sid.end("SignerInfo issuer")?;
        let digest = digest_alg(&r.next("SignerInfo digest")?)?;
        let signed_attrs = r
            .optional(der::ctx(0), "signed attributes")?
            .ok_or(Error::Malformed("no signed attributes"))?;
        let mut alg = r.expect(der::SEQUENCE, "signature algorithm")?.reader();
        let matches = match alg.expect(der::OID, "signature algorithm")?.body {
            oid::RSA => true,
            oid::SHA256_RSA => digest == Alg::Sha256,
            oid::SHA384_RSA => digest == Alg::Sha384,
            oid::SHA512_RSA => digest == Alg::Sha512,
            _ => return Err(Error::Unsupported("signature algorithm")),
        };
        if !matches {
            return Err(Error::Malformed("signature and digest algorithms differ"));
        }
        alg.optional(der::NULL, "signature algorithm")?;
        alg.end("signature algorithm")?;
        let signature = r.expect(der::OCTET_STRING, "signature")?.body;
        let unsigned_attrs = r.optional(der::ctx(1), "unsigned attributes")?;
        r.end("SignerInfo")?;
        Ok(SignerInfo {
            issuer,
            serial,
            digest,
            signed_attrs,
            signature,
            unsigned_attrs,
        })
    }

    /// The signer's certificate among `certs`.
    pub fn cert<'c>(&self, certs: &'c [Cert<'a>]) -> Result<&'c Cert<'a>, Error> {
        certs
            .iter()
            .find(|c| c.issuer == self.issuer && c.serial == self.serial)
            .ok_or(Error::Malformed("signer's certificate missing"))
    }

    pub fn hash(&self, data: &[u8]) -> Vec<u8> {
        Hasher::digest(self.digest, data)[..self.digest.output_len()].to_vec()
    }

    /// Checks the signed attributes and the signature with `cert`: the content type is
    /// `content_type` (None: the attribute may be missing, and is otherwise data), the message
    /// digest is this signer's hash of `content`, and `cert`'s key signed the attributes.
    /// Returns the signing-time attribute, when there is one.
    pub fn check(
        &self,
        cert: &Cert<'_>,
        content_type: Option<&[u8]>,
        content: &[u8],
    ) -> Result<Option<i64>, Error> {
        let attrs = attributes(&self.signed_attrs)?;
        match (find(&attrs, oid::CONTENT_TYPE), content_type) {
            (Some(v), want) => {
                if v.expect(der::OID, "content type")?.body != want.unwrap_or(oid::DATA) {
                    return Err(Error::Malformed("content type attribute"));
                }
            }
            (None, Some(_)) => return Err(Error::Malformed("no content type attribute")),
            (None, None) => {}
        }
        let md = find(&attrs, oid::MESSAGE_DIGEST)
            .ok_or(Error::Malformed("no message digest attribute"))?
            .expect(der::OCTET_STRING, "message digest")?
            .body;
        if md != self.hash(content).as_slice() {
            return Err(Error::DigestMismatch);
        }
        // the signature covers the attributes encoded as a SET (RFC 5652 §5.4)
        let mut set = self.signed_attrs.raw.to_vec();
        set[0] = der::SET;
        cert.verifies(self.digest, &self.hash(&set), self.signature)?;
        find(&attrs, oid::SIGNING_TIME)
            .map(|v| time::parse(&v))
            .transpose()
    }

    /// The unsigned attribute `t`.
    pub fn unsigned(&self, t: &[u8]) -> Result<Option<Tlv<'a>>, Error> {
        match &self.unsigned_attrs {
            Some(u) => Ok(find(&attributes(u)?, t)),
            None => Ok(None),
        }
    }
}

/// A ContentInfo holding SignedData with exactly one signer.
pub fn signed_data(content_info: Tlv<'_>) -> Result<SignedData<'_>, Error> {
    let mut ci = content_info.expect(der::SEQUENCE, "ContentInfo")?.reader();
    if ci.expect(der::OID, "ContentInfo")?.body != oid::SIGNED_DATA {
        return Err(Error::Malformed("not SignedData"));
    }
    let explicit = ci.expect(der::ctx(0), "ContentInfo")?;
    ci.end("ContentInfo")?;
    let mut sd = der::single(explicit.body, der::SEQUENCE, "SignedData")?.reader();
    let version = der::small_int(&sd.next("SignedData version")?, "SignedData version")?;
    if !(1..=3).contains(&version) {
        return Err(Error::Unsupported("SignedData version"));
    }
    sd.expect(der::SET, "digest algorithms")?;
    let mut encap = sd.expect(der::SEQUENCE, "content")?.reader();
    let content_type = encap.expect(der::OID, "content type")?.body;
    let mut inner = encap.expect(der::ctx(0), "content")?.reader();
    encap.end("content")?;
    let content = inner.next("content")?;
    inner.end("content")?;
    let certs = match sd.optional(der::ctx(0), "certificates")? {
        Some(c) => x509::bag(&c)?,
        None => vec![],
    };
    sd.optional(der::ctx(1), "revocation lists")?;
    let mut signers = sd.expect(der::SET, "signers")?.reader();
    sd.end("SignedData")?;
    let signer = SignerInfo::parse(signers.next("signers")?)?;
    signers.end("more than one signer")?;
    Ok(SignedData {
        content_type,
        content,
        certs,
        signer,
    })
}

/// A TSTInfo's message imprint and generation time (RFC 3161 §2.4.2).
pub fn tst_info(tst: &[u8]) -> Result<(Alg, &[u8], i64), Error> {
    let mut r = der::single(tst, der::SEQUENCE, "TSTInfo")?.reader();
    if der::small_int(&r.next("TSTInfo version")?, "TSTInfo version")? != 1 {
        return Err(Error::Unsupported("TSTInfo version"));
    }
    r.expect(der::OID, "TSTInfo policy")?;
    let mut mi = r.expect(der::SEQUENCE, "TSTInfo imprint")?.reader();
    let alg = digest_alg(&mi.next("TSTInfo imprint")?)?;
    let hashed = mi.expect(der::OCTET_STRING, "TSTInfo imprint")?.body;
    mi.end("TSTInfo imprint")?;
    r.expect(der::INTEGER, "TSTInfo serial")?;
    let gen_time = time::parse(&r.expect(der::GENERALIZED_TIME, "TSTInfo time")?)?;
    Ok((alg, hashed, gen_time))
}
