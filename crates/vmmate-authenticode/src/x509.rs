//! The parts of an X.509 certificate the check needs: the signed bytes, issuer and serial (to
//! find a signer's certificate), the subject's O, validity, the RSA key and extended key usage.

use vmmate_crypto::hash::Alg;

use crate::der::{self, Reader, Tlv};
use crate::{Error, oid, time};

#[derive(Debug, Clone)]
pub struct Cert<'a> {
    /// The whole certificate (DER), for the trust store.
    pub raw: &'a [u8],
    tbs: &'a [u8],
    /// None: an algorithm we do not check (only an error when this signature is checked).
    sig_alg: Option<Alg>,
    sig: &'a [u8],
    pub serial: &'a [u8],
    /// Issuer and subject Names, as encoded (compared byte for byte).
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    /// Validity, seconds since 1970 UTC.
    pub not_before: i64,
    pub not_after: i64,
    /// RSA modulus and exponent; None for another key type.
    rsa: Option<RsaKey<'a>>,
    /// The extended key usages (OID contents); None without the extension.
    eku: Option<Vec<&'a [u8]>>,
}

/// A certificate signature algorithm we check: RSA PKCS#1 v1.5 with SHA-2.
fn rsa_sig_alg(v: &Tlv<'_>) -> Result<Alg, Error> {
    let mut r = v.expect(der::SEQUENCE, "algorithm")?.reader();
    let o = r.expect(der::OID, "algorithm")?.body;
    let alg = match o {
        oid::SHA256_RSA => Alg::Sha256,
        oid::SHA384_RSA => Alg::Sha384,
        oid::SHA512_RSA => Alg::Sha512,
        _ => return Err(Error::Unsupported("certificate signature algorithm")),
    };
    // parameters: NULL or absent
    r.optional(der::NULL, "algorithm")?;
    r.end("algorithm")?;
    Ok(alg)
}

/// The values of every attribute `kind` in a Name (RDNSequence), as text.
pub fn name_values(name: &[u8], kind: &[u8]) -> Result<Vec<String>, Error> {
    Ok(name_attrs(name)?
        .into_iter()
        .filter(|(t, _)| *t == kind)
        .map(|(_, v)| v)
        .collect())
}

/// Every attribute of a Name (RDNSequence), in order: (type OID, value as text). A value that
/// is not a text string is refused.
pub fn name_attrs(name: &[u8]) -> Result<Vec<(&[u8], String)>, Error> {
    let mut out = vec![];
    let mut rdns = der::single(name, der::SEQUENCE, "Name")?.reader();
    while !rdns.is_empty() {
        let mut set = rdns.expect(der::SET, "Name")?.reader();
        while !set.is_empty() {
            let mut atv = set.expect(der::SEQUENCE, "Name")?.reader();
            let t = atv.expect(der::OID, "Name")?.body;
            let v = atv.next("Name")?;
            atv.end("Name")?;
            match v.tag {
                der::PRINTABLE_STRING | der::UTF8_STRING | der::IA5_STRING => out.push((
                    t,
                    String::from_utf8(v.body.to_vec())
                        .map_err(|_| Error::Malformed("Name text"))?,
                )),
                _ => return Err(Error::Unsupported("Name string type")),
            }
        }
    }
    Ok(out)
}

/// An RSA public key: modulus and exponent, big-endian.
type RsaKey<'a> = (&'a [u8], &'a [u8]);

fn rsa_key<'a>(spki: &Tlv<'a>) -> Result<Option<RsaKey<'a>>, Error> {
    let mut r = spki.expect(der::SEQUENCE, "public key")?.reader();
    let mut alg = r.expect(der::SEQUENCE, "public key")?.reader();
    if alg.expect(der::OID, "public key")?.body != oid::RSA {
        return Ok(None);
    }
    let bits = r.expect(der::BIT_STRING, "public key")?.body;
    r.end("public key")?;
    let key = match bits {
        [0, key @ ..] => key,
        _ => return Err(Error::Malformed("public key")),
    };
    let mut k = der::single(key, der::SEQUENCE, "RSA key")?.reader();
    let n = der::unsigned(&k.next("RSA key")?, "RSA key")?;
    let e = der::unsigned(&k.next("RSA key")?, "RSA key")?;
    k.end("RSA key")?;
    Ok(Some((n, e)))
}

fn eku<'a>(exts: &Tlv<'a>) -> Result<Option<Vec<&'a [u8]>>, Error> {
    let mut list = der::single(exts.body, der::SEQUENCE, "extensions")?.reader();
    while !list.is_empty() {
        let mut ext = list.expect(der::SEQUENCE, "extension")?.reader();
        let id = ext.expect(der::OID, "extension")?.body;
        ext.optional(der::BOOLEAN, "extension")?;
        let value = ext.expect(der::OCTET_STRING, "extension")?.body;
        ext.end("extension")?;
        if id == oid::EXT_KEY_USAGE {
            let mut out = vec![];
            let mut s = der::single(value, der::SEQUENCE, "extended key usage")?.reader();
            while !s.is_empty() {
                out.push(s.expect(der::OID, "extended key usage")?.body);
            }
            return Ok(Some(out));
        }
    }
    Ok(None)
}

impl<'a> Cert<'a> {
    pub fn parse(v: Tlv<'a>) -> Result<Cert<'a>, Error> {
        let mut c = v.expect(der::SEQUENCE, "certificate")?.reader();
        let tbs = c.expect(der::SEQUENCE, "certificate")?;
        let sig_alg = rsa_sig_alg(&c.next("certificate")?);
        let sig = c.expect(der::BIT_STRING, "certificate")?.body;
        c.end("certificate")?;
        let mut t = tbs.reader();
        t.optional(der::ctx(0), "certificate version")?;
        let serial = t.expect(der::INTEGER, "certificate serial")?.body;
        t.expect(der::SEQUENCE, "certificate")?;
        let issuer = t.expect(der::SEQUENCE, "certificate issuer")?.raw;
        let mut validity = t.expect(der::SEQUENCE, "certificate validity")?.reader();
        let not_before = time::parse(&validity.next("certificate validity")?)?;
        let not_after = time::parse(&validity.next("certificate validity")?)?;
        validity.end("certificate validity")?;
        let subject = t.expect(der::SEQUENCE, "certificate subject")?.raw;
        let rsa = rsa_key(&t.next("certificate key")?)?;
        t.optional(0x81, "certificate")?;
        t.optional(0x82, "certificate")?;
        let eku = match t.optional(der::ctx(3), "certificate extensions")? {
            Some(e) => eku(&e)?,
            None => None,
        };
        t.end("certificate")?;
        Ok(Cert {
            raw: v.raw,
            tbs: tbs.raw,
            sig_alg: sig_alg.ok(),
            sig: match sig {
                [0, s @ ..] => s,
                _ => return Err(Error::Malformed("certificate signature")),
            },
            serial,
            issuer,
            subject,
            not_before,
            not_after,
            rsa,
            eku,
        })
    }

    /// Whether `sig` is this certificate's key's RSA PKCS#1 v1.5 signature of the hash `h`.
    pub fn verifies(&self, alg: Alg, h: &[u8], sig: &[u8]) -> Result<(), Error> {
        let (n, e) = self.rsa.ok_or(Error::Unsupported("public key type"))?;
        let key = vmmate_crypto::rsa::PublicKey::new(n, e)
            .map_err(|_| Error::Unsupported("RSA key size"))?;
        if key.bits() < 2048 {
            return Err(Error::Unsupported("RSA key under 2048 bits"));
        }
        if key.verify_pkcs1(Some(alg), h, sig) {
            return Ok(());
        }
        // the DigestInfo without the NULL parameters (RFC 8017 §9.2 note 1 allows both)
        let p = vmmate_crypto::rsa::digest_info_prefix(alg);
        let alg_oid = &p[4..p.len() - 4];
        let mut t = vec![0x30, 0, 0x30, alg_oid.len() as u8];
        t.extend_from_slice(alg_oid);
        t.extend_from_slice(&[0x04, h.len() as u8]);
        t.extend_from_slice(h);
        t[1] = (t.len() - 2) as u8;
        if key.verify_pkcs1(None, &t, sig) {
            Ok(())
        } else {
            Err(Error::BadSignature)
        }
    }

    /// Whether `issuer` signed this certificate.
    pub fn signed_by(&self, issuer: &Cert<'_>) -> Result<(), Error> {
        let alg = self
            .sig_alg
            .ok_or(Error::Unsupported("certificate signature algorithm"))?;
        let h = vmmate_crypto::hash::Hasher::digest(alg, self.tbs);
        issuer.verifies(alg, &h[..alg.output_len()], self.sig)
    }

    /// The certificate allows `usage` (an extended key usage OID).
    pub fn allows(&self, usage: &[u8]) -> bool {
        self.eku.as_ref().is_some_and(|u| u.contains(&usage))
    }

    pub fn subject_values(&self, kind: &[u8]) -> Result<Vec<String>, Error> {
        name_values(self.subject, kind)
    }

    pub fn subject_attrs(&self) -> Result<Vec<(&'a [u8], String)>, Error> {
        name_attrs(self.subject)
    }
}

/// Most certificates a SignedData may carry (SteamSetup.exe's has 6): every chain step tries each
/// same-subject candidate with an RSA verify, so a crafted bag must stay small.
pub const MAX_CERTS: usize = 32;

/// The certificates of a SignedData's `certificates` field (at most [`MAX_CERTS`] entries).
pub fn bag<'a>(certs: &Tlv<'a>) -> Result<Vec<Cert<'a>>, Error> {
    let mut r: Reader<'a> = certs.reader();
    let mut out = vec![];
    let mut n = 0;
    while !r.is_empty() {
        n += 1;
        if n > MAX_CERTS {
            return Err(Error::Malformed("more than 32 certificates"));
        }
        let v = r.next("certificates")?;
        // other certificate formats ([0]..[3] alternatives) are not X.509 and are skipped
        if v.tag == der::SEQUENCE {
            out.push(Cert::parse(v)?);
        }
    }
    Ok(out)
}
