//! The chains of a [`Verified`] signature in the system trust store (macOS SecTrust), at the
//! timestamp's time: the signer's with Apple's code-signing policy (code-signing extended key
//! usage), the timestamp's with the time-stamping policy. Revocation is not fetched (no network
//! from here; the installer's own TLS download and the pin cover the transport). Elsewhere there
//! is no trust store to ask and every signature is refused.

use crate::{Error, Verified};

/// Accepts `v` when both its chains end at an anchor macOS trusts.
pub fn evaluate(v: &Verified) -> Result<(), Error> {
    imp::evaluate_chain(&v.signer_chain, v.signed_at, imp::Purpose::CodeSigning, &[])?;
    imp::evaluate_chain(
        &v.timestamp_chain,
        v.signed_at,
        imp::Purpose::TimeStamping,
        &[],
    )
}

/// Accepts `v` when both its chains end at one of `anchors` (DER certificates).
#[cfg(test)]
pub(crate) fn evaluate_with_anchors(v: &Verified, anchors: &[Vec<u8>]) -> Result<(), Error> {
    imp::evaluate_chain(
        &v.signer_chain,
        v.signed_at,
        imp::Purpose::CodeSigning,
        anchors,
    )?;
    imp::evaluate_chain(
        &v.timestamp_chain,
        v.signed_at,
        imp::Purpose::TimeStamping,
        anchors,
    )
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use crate::Error;

    pub enum Purpose {
        CodeSigning,
        TimeStamping,
    }

    pub fn evaluate_chain(
        _chain: &[Vec<u8>],
        _at: i64,
        _p: Purpose,
        _anchors: &[Vec<u8>],
    ) -> Result<(), Error> {
        Err(Error::Trust("no trust store on this platform".into()))
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;

    use crate::Error;

    type CFTypeRef = *const c_void;

    #[repr(C)]
    struct Opaque {
        _p: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: Opaque;
        fn CFDataCreate(alloc: CFTypeRef, bytes: *const u8, len: isize) -> CFTypeRef;
        fn CFArrayCreate(
            alloc: CFTypeRef,
            values: *const CFTypeRef,
            n: isize,
            cb: *const Opaque,
        ) -> CFTypeRef;
        fn CFDateCreate(alloc: CFTypeRef, at: f64) -> CFTypeRef;
        fn CFErrorGetCode(e: CFTypeRef) -> isize;
        fn CFRelease(t: CFTypeRef);
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecPolicyAppleCodeSigning: CFTypeRef;
        static kSecPolicyAppleTimeStamping: CFTypeRef;
        fn SecCertificateCreateWithData(alloc: CFTypeRef, data: CFTypeRef) -> CFTypeRef;
        fn SecPolicyCreateWithProperties(id: CFTypeRef, props: CFTypeRef) -> CFTypeRef;
        fn SecTrustCreateWithCertificates(
            certs: CFTypeRef,
            policies: CFTypeRef,
            trust: *mut CFTypeRef,
        ) -> i32;
        fn SecTrustSetAnchorCertificates(trust: CFTypeRef, anchors: CFTypeRef) -> i32;
        fn SecTrustSetVerifyDate(trust: CFTypeRef, date: CFTypeRef) -> i32;
        fn SecTrustSetNetworkFetchAllowed(trust: CFTypeRef, allowed: u8) -> i32;
        fn SecTrustEvaluateWithError(trust: CFTypeRef, error: *mut CFTypeRef) -> bool;
    }

    /// CFAbsoluteTime counts from 2001-01-01 UTC.
    const CF_EPOCH: i64 = 978_307_200;

    struct Cf(CFTypeRef);
    impl Drop for Cf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: an owned (Create/Copy) reference, released once.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    pub enum Purpose {
        CodeSigning,
        TimeStamping,
    }

    fn made(r: CFTypeRef, what: &str) -> Result<Cf, Error> {
        if r.is_null() {
            Err(Error::Trust(format!("{what} could not be made")))
        } else {
            Ok(Cf(r))
        }
    }

    pub fn evaluate_chain(
        chain: &[Vec<u8>],
        at: i64,
        p: Purpose,
        anchors: &[Vec<u8>],
    ) -> Result<(), Error> {
        if chain.is_empty() {
            return Err(Error::Trust("no certificate".into()));
        }
        // SAFETY: CoreFoundation/Security calls on objects owned by Cf guards (released once
        // each), byte slices that outlive the calls that copy them, and the framework's
        // constant policy identifiers.
        unsafe {
            let mut certs = vec![];
            for der in chain {
                let data = made(
                    CFDataCreate(std::ptr::null(), der.as_ptr(), der.len() as isize),
                    "certificate data",
                )?;
                certs.push(made(
                    SecCertificateCreateWithData(std::ptr::null(), data.0),
                    "certificate",
                )?);
            }
            let refs: Vec<CFTypeRef> = certs.iter().map(|c| c.0).collect();
            let array = made(
                CFArrayCreate(
                    std::ptr::null(),
                    refs.as_ptr(),
                    refs.len() as isize,
                    &kCFTypeArrayCallBacks,
                ),
                "certificate list",
            )?;
            let id = match p {
                Purpose::CodeSigning => kSecPolicyAppleCodeSigning,
                Purpose::TimeStamping => kSecPolicyAppleTimeStamping,
            };
            let policy = made(
                SecPolicyCreateWithProperties(id, std::ptr::null()),
                "trust policy",
            )?;
            let mut trust: CFTypeRef = std::ptr::null();
            let st = SecTrustCreateWithCertificates(array.0, policy.0, &mut trust);
            let trust = made(trust, "trust")?;
            if st != 0 {
                return Err(Error::Trust(format!("SecTrustCreateWithCertificates {st}")));
            }
            if !anchors.is_empty() {
                let mut anchor_certs = vec![];
                for der in anchors {
                    let data = made(
                        CFDataCreate(std::ptr::null(), der.as_ptr(), der.len() as isize),
                        "anchor certificate data",
                    )?;
                    anchor_certs.push(made(
                        SecCertificateCreateWithData(std::ptr::null(), data.0),
                        "anchor certificate",
                    )?);
                }
                let anchor_refs: Vec<CFTypeRef> = anchor_certs.iter().map(|c| c.0).collect();
                let anchor_array = made(
                    CFArrayCreate(
                        std::ptr::null(),
                        anchor_refs.as_ptr(),
                        anchor_refs.len() as isize,
                        &kCFTypeArrayCallBacks,
                    ),
                    "anchor certificate list",
                )?;
                let st = SecTrustSetAnchorCertificates(trust.0, anchor_array.0);
                if st != 0 {
                    return Err(Error::Trust(format!("SecTrustSetAnchorCertificates {st}")));
                }
            }
            let date = made(
                CFDateCreate(std::ptr::null(), (at - CF_EPOCH) as f64),
                "date",
            )?;
            let st = SecTrustSetVerifyDate(trust.0, date.0);
            if st != 0 {
                return Err(Error::Trust(format!("SecTrustSetVerifyDate {st}")));
            }
            let st = SecTrustSetNetworkFetchAllowed(trust.0, 0);
            if st != 0 {
                return Err(Error::Trust(format!("SecTrustSetNetworkFetchAllowed {st}")));
            }
            let mut err: CFTypeRef = std::ptr::null();
            if SecTrustEvaluateWithError(trust.0, &mut err) {
                return Ok(());
            }
            let code = if err.is_null() {
                0
            } else {
                let e = Cf(err);
                CFErrorGetCode(e.0)
            };
            Err(Error::Trust(format!(
                "{} chain refused (OSStatus {code})",
                match p {
                    Purpose::CodeSigning => "code-signing",
                    Purpose::TimeStamping => "time-stamping",
                }
            )))
        }
    }
}
