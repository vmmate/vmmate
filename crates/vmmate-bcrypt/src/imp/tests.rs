// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bcrypt/LICENSE)
//! Host tests of the exports' semantics (Wine's copy is absent on the host: every decline is None).
//! Built where the provider serves (aarch64, ARM64EC: imp.rs AES_AVAILABLE, and the x86 test builds
//! with the serve-x86 feature); elsewhere every algorithm declines to Wine. AES is ARMv8-only
//! (vmmate-crypto): on x86 its tests are left out and the AES steps of the others are skipped.

#![cfg(any(
    target_arch = "aarch64",
    target_arch = "arm64ec",
    feature = "serve-x86"
))]
#![allow(
    clippy::undocumented_unsafe_blocks,
    reason = "tests call the exports with valid arguments"
)]

use super::*;

fn w(s: &str) -> Vec<u16> {
    wide_z(s)
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn open(name: &str, flags: u32) -> usize {
    let mut h = 0usize;
    let n = w(name);
    assert_eq!(
        unsafe { open_algorithm_provider(&mut h, n.as_ptr(), ptr::null(), flags) },
        Some(0),
        "{name}"
    );
    h
}

fn close(h: usize) {
    assert_eq!(unsafe { close_algorithm_provider(h, 0) }, Some(0));
}

const SHA256_ALG: usize = 0x41;
const HMAC_SHA256_ALG: usize = 0xb1;

#[test]
fn open_declines_what_wine_serves() {
    let mut h = 0usize;
    for n in [
        "ECDSA",
        "ECDH_P256",
        "DSA",
        "3DES",
        "RC4",
        "MD4",
        "PBKDF2",
        "ECDSA_P521",
        "sha256",
    ] {
        let n = w(n);
        assert_eq!(
            unsafe { open_algorithm_provider(&mut h, n.as_ptr(), ptr::null(), 0) },
            None
        );
    }
    let n = w("SHA256");
    let other = w("Some Other Provider");
    assert_eq!(
        unsafe { open_algorithm_provider(&mut h, n.as_ptr(), other.as_ptr(), 0) },
        None
    );
    assert_eq!(
        unsafe { open_algorithm_provider(&mut h, n.as_ptr(), ptr::null(), 0x4) },
        None,
        "unknown flag"
    );
    assert_eq!(
        unsafe { open_algorithm_provider(ptr::null_mut(), n.as_ptr(), ptr::null(), 0) },
        None
    );
    let prim = w("Microsoft Primitive Provider");
    assert_eq!(
        unsafe { open_algorithm_provider(&mut h, n.as_ptr(), prim.as_ptr(), 0) },
        Some(0)
    );
    close(h);
    // pseudo-handles cannot be closed; foreign handles decline
    assert_eq!(
        unsafe { close_algorithm_provider(SHA256_ALG, 0) },
        Some(STATUS_INVALID_HANDLE)
    );
    let fake: Box<[u32; 8]> = Box::new([0x414c_4730, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        unsafe { close_algorithm_provider(&*fake as *const _ as usize, 0) },
        None
    );
    assert_eq!(
        unsafe { hash_data(&*fake as *const _ as usize, ptr::null_mut(), 0, 0) },
        None
    );
}

#[test]
fn one_shot_and_incremental_hashes() {
    let mut out = [0u8; 32];
    let mut msg = *b"abc";
    assert_eq!(
        unsafe {
            hash(
                SHA256_ALG,
                ptr::null_mut(),
                0,
                msg.as_mut_ptr(),
                3,
                out.as_mut_ptr(),
                32,
            )
        },
        Some(0)
    );
    assert_eq!(
        out.to_vec(),
        unhex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
    );
    assert_eq!(
        unsafe {
            hash(
                SHA256_ALG,
                ptr::null_mut(),
                0,
                msg.as_mut_ptr(),
                3,
                out.as_mut_ptr(),
                31,
            )
        },
        Some(STATUS_INVALID_PARAMETER)
    );
    // a secret without an HMAC provider (Wine's tests/bcrypt.c:464)
    let mut key = *b"key\0";
    assert_eq!(
        unsafe {
            hash(
                SHA256_ALG,
                key.as_mut_ptr(),
                4,
                msg.as_mut_ptr(),
                3,
                out.as_mut_ptr(),
                32,
            )
        },
        Some(STATUS_INVALID_PARAMETER)
    );
    // HMAC through the pseudo-handle (RFC 4231 case 2)
    let mut key = *b"Jefe";
    let mut m = *b"what do ya want for nothing?";
    assert_eq!(
        unsafe {
            hash(
                HMAC_SHA256_ALG,
                key.as_mut_ptr(),
                4,
                m.as_mut_ptr(),
                m.len() as u32,
                out.as_mut_ptr(),
                32,
            )
        },
        Some(0)
    );
    assert_eq!(
        out.to_vec(),
        unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
    );

    // BCryptCreateHash: the same refusal (Wine's create_hash serves both)
    let mut hh = 0usize;
    assert_eq!(
        unsafe {
            create_hash(
                SHA256_ALG,
                &mut hh,
                ptr::null_mut(),
                0,
                key.as_mut_ptr(),
                4,
                0,
            )
        },
        Some(STATUS_INVALID_PARAMETER)
    );
    assert_eq!(hh, 0);

    // incremental on an opened HMAC provider, reusable, duplicated mid-way
    let a = open("SHA256", HMAC_FLAG);
    let mut hh = 0usize;
    assert_eq!(
        unsafe {
            create_hash(
                a,
                &mut hh,
                ptr::null_mut(),
                0,
                key.as_mut_ptr(),
                4,
                REUSABLE_FLAG,
            )
        },
        Some(0)
    );
    unsafe {
        assert_eq!(hash_data(hh, m.as_mut_ptr(), 10, 0), Some(0));
        let mut dup = 0usize;
        assert_eq!(duplicate_hash(hh, &mut dup, ptr::null_mut(), 0, 0), Some(0));
        assert_eq!(
            hash_data(hh, m.as_mut_ptr().add(10), m.len() as u32 - 10, 0),
            Some(0)
        );
        assert_eq!(finish_hash(hh, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(
            out.to_vec(),
            unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
        // reusable: the same message again
        assert_eq!(hash_data(hh, m.as_mut_ptr(), m.len() as u32, 0), Some(0));
        assert_eq!(finish_hash(hh, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(
            out.to_vec(),
            unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
        assert_eq!(
            hash_data(dup, m.as_mut_ptr().add(10), m.len() as u32 - 10, 0),
            Some(0)
        );
        assert_eq!(finish_hash(dup, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(
            out.to_vec(),
            unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
        assert_eq!(
            finish_hash(dup, out.as_mut_ptr(), 20, 0),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(
            hash_data(dup, ptr::null_mut(), 5, 0),
            Some(0),
            "null input is a no-op"
        );
        assert_eq!(destroy_hash(dup), Some(0));
        assert_eq!(
            destroy_hash(dup),
            None,
            "a destroyed handle is no longer ours"
        );
        assert_eq!(destroy_hash(hh), Some(0));
        // a non-hash algorithm makes no hash (AES is the provider's only one)
        if AES_AVAILABLE {
            let r = open("AES", 0);
            let mut x = 0usize;
            assert_eq!(
                create_hash(r, &mut x, ptr::null_mut(), 0, ptr::null_mut(), 0, 0),
                Some(STATUS_NOT_IMPLEMENTED)
            );
            assert_eq!(
                create_hash(a, &mut x, ptr::null_mut(), 0, ptr::null_mut(), 0, 0x1),
                Some(STATUS_NOT_IMPLEMENTED)
            );
            close(r);
        }
    }
    close(a);
}

/// A secret needs a provider opened with BCRYPT_ALG_HANDLE_HMAC_FLAG, on BCryptCreateHash and BCryptHash
/// alike: Windows answers STATUS_INVALID_PARAMETER (Wine's tests/bcrypt.c test_BcryptHash, run on the
/// Windows test bots: f7ff0845 added it as todo_wine, d9a5080d in wine-11.16 made Wine's create_hash,
/// which serves both exports, refuse it). Older Wine hashes and ignores the secret.
#[test]
fn secret_needs_an_hmac_provider() {
    let mut key = *b"key\0";
    let mut msg = *b"abc";
    let m = msg.as_mut_ptr();
    let mut out = [0u8; 64];
    let create = |alg: usize, sec: *mut u8, n: u32, flags: u32| {
        let mut hh = 0usize;
        let r = unsafe { create_hash(alg, &mut hh, ptr::null_mut(), 0, sec, n, flags) };
        if r == Some(0) {
            assert_ne!(hh, 0);
            assert_eq!(unsafe { destroy_hash(hh) }, Some(0));
        } else {
            assert_eq!(hh, 0, "no handle on a failure");
        }
        r
    };
    // pseudo-handles: MD5, SHA1, SHA256, SHA384, SHA512 and their HMAC twins
    for (plain, mac, len) in [
        (0x21, 0x91, 16),
        (0x31, 0xa1, 20),
        (0x41, 0xb1, 32),
        (0x51, 0xc1, 48),
        (0x61, 0xd1, 64),
    ] {
        let k = key.as_mut_ptr();
        assert_eq!(
            create(plain, k, 4, 0),
            Some(STATUS_INVALID_PARAMETER),
            "{plain:#x}"
        );
        assert_eq!(
            create(plain, k, 4, REUSABLE_FLAG),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(create(plain, ptr::null_mut(), 0, 0), Some(0));
        assert_eq!(create(mac, k, 4, 0), Some(0), "{mac:#x}");
        assert_eq!(create(mac, ptr::null_mut(), 0, REUSABLE_FLAG), Some(0));
        let once = |alg: usize, sec: *mut u8, n: u32, out: &mut [u8]| unsafe {
            hash(alg, sec, n, m, 3, out.as_mut_ptr(), len)
        };
        out.fill(0xcd);
        assert_eq!(once(plain, k, 4, &mut out), Some(STATUS_INVALID_PARAMETER));
        assert!(
            out.iter().all(|&b| b == 0xcd),
            "a refused one-shot writes nothing"
        );
        assert_eq!(once(plain, ptr::null_mut(), 0, &mut out), Some(0));
        assert_eq!(once(mac, k, 4, &mut out), Some(0));
    }
    // a non-null secret of length 0 is still a secret (Wine tests the pointer)
    assert_eq!(
        create(SHA256_ALG, key.as_mut_ptr(), 0, 0),
        Some(STATUS_INVALID_PARAMETER)
    );
    assert_eq!(create(HMAC_SHA256_ALG, key.as_mut_ptr(), 0, 0), Some(0));
    // unknown flags are checked first (BCryptCreateHash's own check, before create_hash)
    assert_eq!(
        create(SHA256_ALG, key.as_mut_ptr(), 4, 1),
        Some(STATUS_NOT_IMPLEMENTED)
    );
    // opened providers: plain, reusable (the flag on the provider), HMAC, HMAC + reusable
    for (flags, ok) in [
        (0, false),
        (REUSABLE_FLAG, false),
        (HMAC_FLAG, true),
        (HMAC_FLAG | REUSABLE_FLAG, true),
    ] {
        let a = open("SHA256", flags);
        let want = if ok {
            Some(0)
        } else {
            Some(STATUS_INVALID_PARAMETER)
        };
        assert_eq!(
            create(a, key.as_mut_ptr(), 4, 0),
            want,
            "provider flags {flags:#x}"
        );
        assert_eq!(create(a, key.as_mut_ptr(), 4, REUSABLE_FLAG), want);
        assert_eq!(create(a, ptr::null_mut(), 0, 0), Some(0));
        let r = unsafe { hash(a, key.as_mut_ptr(), 4, m, 3, out.as_mut_ptr(), 32) };
        assert_eq!(r, want, "BCryptHash, provider flags {flags:#x}");
        close(a);
    }
    // a non-hash provider: the secret check comes first, as in Wine's create_hash
    if AES_AVAILABLE {
        let a = open("AES", 0);
        assert_eq!(
            create(a, key.as_mut_ptr(), 4, 0),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(
            create(a, ptr::null_mut(), 0, 0),
            Some(STATUS_NOT_IMPLEMENTED)
        );
        close(a);
    }
}

#[test]
fn properties() {
    let mut v = 0u32;
    let mut sz = 0u32;
    let p = |s: &str| w(s);
    unsafe {
        let ol = p("ObjectLength");
        assert_eq!(
            get_property(SHA256_ALG, ol.as_ptr(), (&raw mut v).cast(), 4, &mut sz, 0),
            Some(0)
        );
        assert_eq!((v, sz), (286, 4));
        let hl = p("HashDigestLength");
        assert_eq!(
            get_property(SHA256_ALG, hl.as_ptr(), (&raw mut v).cast(), 4, &mut sz, 0),
            Some(0)
        );
        assert_eq!(v, 32);
        assert_eq!(
            get_property(SHA256_ALG, hl.as_ptr(), (&raw mut v).cast(), 3, &mut sz, 0),
            Some(STATUS_BUFFER_TOO_SMALL)
        );
        let mut name = [0u16; 16];
        let an = p("AlgorithmName");
        assert_eq!(
            get_property(
                SHA256_ALG,
                an.as_ptr(),
                name.as_mut_ptr().cast(),
                32,
                &mut sz,
                0
            ),
            Some(0)
        );
        assert_eq!(sz, 14);
        assert_eq!(&name[..7], &w("SHA256")[..]);
        if !AES_AVAILABLE {
            return;
        }
        let aes = open("AES", 0);
        let mut buf = [0u16; 32];
        let cm = p("ChainingMode");
        assert_eq!(
            get_property(aes, cm.as_ptr(), buf.as_mut_ptr().cast(), 64, &mut sz, 0),
            Some(0)
        );
        assert_eq!((&buf[..16], sz), (&w("ChainingModeCBC")[..], 64));
        let mut gcm = w("ChainingModeGCM");
        assert_eq!(
            set_property(aes, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0),
            Some(0)
        );
        let tl = p("AuthTagLength");
        let mut l = [0u32; 3];
        assert_eq!(
            get_property(aes, tl.as_ptr(), l.as_mut_ptr().cast(), 12, &mut sz, 0),
            Some(0)
        );
        assert_eq!(l, [12, 16, 1]);
        let mut ccm = w("ChainingModeCCM");
        assert_eq!(
            set_property(aes, cm.as_ptr(), ccm.as_mut_ptr().cast(), 32, 0),
            Some(STATUS_NOT_IMPLEMENTED)
        );
        assert_eq!(
            set_property(SHA256_ALG, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0),
            Some(STATUS_ACCESS_DENIED)
        );
        assert_eq!(
            get_property(aes, ptr::null(), ptr::null_mut(), 0, &mut sz, 0),
            Some(STATUS_INVALID_PARAMETER)
        );
        let bogus = p("NoSuchProperty");
        assert_eq!(
            get_property(aes, bogus.as_ptr(), ptr::null_mut(), 0, &mut sz, 0),
            Some(STATUS_NOT_IMPLEMENTED)
        );
        close(aes);
    }
}

fn gen_key(alg: usize, secret: &[u8]) -> Result<usize, i32> {
    let mut k = 0usize;
    let mut s = secret.to_vec();
    match unsafe {
        generate_symmetric_key(
            alg,
            &mut k,
            ptr::null_mut(),
            0,
            s.as_mut_ptr(),
            s.len() as u32,
            0,
        )
    } {
        Some(0) => Ok(k),
        Some(e) => Err(e),
        None => panic!("declined"),
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
fn enc(k: usize, data: &[u8], iv: Option<&mut [u8; 16]>, flags: u32) -> (i32, Vec<u8>) {
    let mut inp = data.to_vec();
    let mut out = vec![0u8; data.len() + 16];
    let mut r = 0u32;
    let (ivp, ivl) = iv.map_or((ptr::null_mut(), 0), |v| (v.as_mut_ptr(), 16));
    let s = unsafe {
        encrypt(
            k,
            inp.as_mut_ptr(),
            inp.len() as u32,
            ptr::null_mut(),
            ivp,
            ivl,
            out.as_mut_ptr(),
            out.len() as u32,
            &mut r,
            flags,
        )
    }
    .unwrap();
    out.truncate(r as usize);
    (s, out)
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
fn dec(k: usize, data: &[u8], iv: Option<&mut [u8; 16]>, flags: u32) -> (i32, Vec<u8>) {
    let mut inp = data.to_vec();
    let mut out = vec![0u8; data.len()];
    let mut r = 0u32;
    let (ivp, ivl) = iv.map_or((ptr::null_mut(), 0), |v| (v.as_mut_ptr(), 16));
    let s = unsafe {
        decrypt(
            k,
            inp.as_mut_ptr(),
            inp.len() as u32,
            ptr::null_mut(),
            ivp,
            ivl,
            out.as_mut_ptr(),
            out.len() as u32,
            &mut r,
            flags,
        )
    }
    .unwrap();
    out.truncate(r as usize);
    (s, out)
}

#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn aes_key_lengths_and_cbc() {
    let aes = open("AES", 0);
    assert_eq!(gen_key(aes, &[1; 17]), Err(STATUS_INVALID_PARAMETER));
    assert_eq!(gen_key(aes, &[1; 8]), Err(STATUS_INVALID_PARAMETER));
    let k40 = gen_key(aes, &[2; 40]).unwrap(); // clamped to 256 bits
    let mut ks = 0u32;
    let mut sz = 0u32;
    let strength = w("KeyStrength");
    assert_eq!(
        unsafe { get_property(k40, strength.as_ptr(), (&raw mut ks).cast(), 4, &mut sz, 0) },
        Some(0)
    );
    assert_eq!(ks, 256);
    assert_eq!(unsafe { destroy_key(k40) }, Some(0));

    // FIPS 197 / SP 800-38A F.2.1 CBC-AES128
    let key = unhex("2b7e151628aed2a6abf7158809cf4f3c");
    let k = gen_key(aes, &key).unwrap();
    let pt = unhex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
    let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
        .try_into()
        .unwrap();
    let (s, ct) = enc(k, &pt, Some(&mut iv), 0);
    assert_eq!(s, 0);
    assert_eq!(
        ct,
        unhex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2")
    );
    assert_eq!(
        iv.to_vec(),
        ct[16..].to_vec(),
        "the IV comes back as the last ciphertext block"
    );
    // a second call with no IV continues the chain
    let (_, ct2) = enc(k, &pt, None, 0);
    let mut iv3 = iv;
    let mut k2 = gen_key(aes, &key).unwrap();
    let (_, ct3) = enc(k2, &pt, Some(&mut iv3), 0);
    assert_eq!(ct2, ct3);
    unsafe { destroy_key(k2) };
    // padding round trip of every length 0..40
    for n in 0..40 {
        let m: Vec<u8> = (0..n as u8).collect();
        let mut iv = [7u8; 16];
        let (s, c) = enc(k, &m, Some(&mut iv), BLOCK_PADDING);
        assert_eq!((s, c.len()), (0, (n + 16) & !15));
        let mut iv = [7u8; 16];
        let (s, p) = dec(k, &c, Some(&mut iv), BLOCK_PADDING);
        assert_eq!((s, p), (0, m));
    }
    // unpadding, Wine's rule: last byte 0..=16 removes that many bytes (0 and inconsistent pad
    // bytes are accepted, as Wine), > 16 fails with ret_len = n and no decrypted body left
    let zero_iv = [0u8; 16];
    for last in [0u8, 1, 5, 16, 17, 0x80, 0xff] {
        // a fresh key each time: a failed call still advances the chain (as Wine's unix side)
        let k = gen_key(aes, &key).unwrap();
        let mut blk = [0x33u8; 32];
        blk[31] = last;
        let mut iv = zero_iv;
        let (_, c) = enc(k, &blk, Some(&mut iv), 0);
        let mut inp = c.clone();
        let mut out = vec![0xeeu8; 32];
        let mut r = 0u32;
        let mut iv = zero_iv;
        let s = unsafe {
            decrypt(
                k,
                inp.as_mut_ptr(),
                32,
                ptr::null_mut(),
                iv.as_mut_ptr(),
                16,
                out.as_mut_ptr(),
                32,
                &mut r,
                BLOCK_PADDING,
            )
        }
        .unwrap();
        if last <= 16 {
            let keep = 32 - usize::from(last);
            assert_eq!((s, r as usize), (0, keep), "pad {last}");
            assert_eq!(&out[..keep], &blk[..keep]);
            assert!(
                out[keep..].iter().all(|&b| b == 0xee),
                "nothing past ret_len"
            );
        } else {
            assert_eq!((s, r), (STATUS_UNSUCCESSFUL, 32), "pad {last}");
            assert!(out[..16].iter().all(|&b| b == 0), "body wiped");
            assert!(
                out[16..].iter().all(|&b| b == 0xee),
                "last block never written"
            );
        }
        // valid padding but a buffer one byte short of the result: TOO_SMALL, the needed size
        if (1..16).contains(&last) {
            let keep = 32 - usize::from(last);
            let mut out = vec![0xeeu8; 32];
            let mut iv = zero_iv;
            let s = unsafe {
                decrypt(
                    k,
                    inp.as_mut_ptr(),
                    32,
                    ptr::null_mut(),
                    iv.as_mut_ptr(),
                    16,
                    out.as_mut_ptr(),
                    keep as u32 - 1,
                    &mut r,
                    BLOCK_PADDING,
                )
            }
            .unwrap();
            assert_eq!((s, r as usize), (STATUS_BUFFER_TOO_SMALL, keep));
            assert!(
                out[16..].iter().all(|&b| b == 0xee),
                "no tail bytes written"
            );
        }
        unsafe { destroy_key(k) };
    }
    // sizes
    assert_eq!(enc(k, &[0; 15], None, 0).0, STATUS_INVALID_BUFFER_SIZE);
    assert_eq!(
        dec(k, &[0; 15], None, BLOCK_PADDING).0,
        STATUS_INVALID_BUFFER_SIZE
    );
    // in place
    let mut buf = pt.clone();
    let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
        .try_into()
        .unwrap();
    let mut r = 0u32;
    let p = buf.as_mut_ptr();
    assert_eq!(
        unsafe {
            encrypt(
                k,
                p,
                32,
                ptr::null_mut(),
                iv.as_mut_ptr(),
                16,
                p,
                32,
                &mut r,
                0,
            )
        },
        Some(0)
    );
    assert_eq!(
        buf,
        unhex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2")
    );
    let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
        .try_into()
        .unwrap();
    assert_eq!(
        unsafe {
            decrypt(
                k,
                p,
                32,
                ptr::null_mut(),
                iv.as_mut_ptr(),
                16,
                p,
                32,
                &mut r,
                0,
            )
        },
        Some(0)
    );
    assert_eq!(buf, pt);
    assert_eq!(
        iv.to_vec(),
        unhex("5086cb9b507219ee95db113a917678b2"),
        "decrypt in place: IV = last ciphertext block"
    );
    // export / import / duplicate
    let kd = w("KeyDataBlob");
    let mut blob = [0u8; 64];
    let mut bl = 0u32;
    assert_eq!(
        unsafe { export_key(k, 0, kd.as_ptr(), blob.as_mut_ptr(), 64, &mut bl, 0) },
        Some(0)
    );
    assert_eq!(bl, 28);
    assert_eq!(&blob[12..28], &key[..]);
    assert_eq!(
        unsafe { export_key(k, 0, kd.as_ptr(), blob.as_mut_ptr(), 27, &mut bl, 0) },
        Some(STATUS_BUFFER_TOO_SMALL)
    );
    // an asymmetric blob of a symmetric key: not supported (MSDN); unknown names: Wine's answer
    for (t, want) in [
        ("RSAPUBLICBLOB", STATUS_NOT_SUPPORTED),
        ("ECCPRIVATEBLOB", STATUS_NOT_SUPPORTED),
        ("PUBLICBLOB", STATUS_NOT_SUPPORTED),
        ("NoSuchBlob", STATUS_NOT_IMPLEMENTED),
    ] {
        let t = w(t);
        bl = 0xcccc_cccc;
        assert_eq!(
            unsafe { export_key(k, 0, t.as_ptr(), blob.as_mut_ptr(), 64, &mut bl, 0) },
            Some(want)
        );
        assert_eq!(bl, 0xcccc_cccc, "nothing written");
    }
    unsafe {
        assert_eq!(
            import_key(
                aes,
                0,
                kd.as_ptr(),
                &mut k2,
                ptr::null_mut(),
                0,
                blob.as_mut_ptr(),
                28,
                0
            ),
            Some(0)
        );
        let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
            .try_into()
            .unwrap();
        let (_, c) = enc(k2, &pt, Some(&mut iv), 0);
        assert_eq!(
            c,
            unhex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2")
        );
        blob[0] ^= 1;
        let mut k3 = 0usize;
        assert_eq!(
            import_key(
                aes,
                0,
                kd.as_ptr(),
                &mut k3,
                ptr::null_mut(),
                0,
                blob.as_mut_ptr(),
                28,
                0
            ),
            Some(STATUS_INVALID_PARAMETER)
        );
        blob[0] ^= 1;
        blob[8] = 0xff; // key length past the blob
        assert_eq!(
            import_key(
                aes,
                0,
                kd.as_ptr(),
                &mut k3,
                ptr::null_mut(),
                0,
                blob.as_mut_ptr(),
                28,
                0
            ),
            Some(STATUS_INVALID_PARAMETER)
        );
        // AES key wrap with k as the KEK
        let wrap = w("Rfc3565KeyWrapBlob");
        let mut wb = [0u8; 40];
        assert_eq!(
            export_key(k2, k, wrap.as_ptr(), wb.as_mut_ptr(), 40, &mut bl, 0),
            Some(0)
        );
        assert_eq!(bl, 24);
        assert_eq!(
            import_key(
                aes,
                k,
                wrap.as_ptr(),
                &mut k3,
                ptr::null_mut(),
                0,
                wb.as_mut_ptr(),
                24,
                0
            ),
            Some(0)
        );
        let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
            .try_into()
            .unwrap();
        assert_eq!(enc(k3, &pt, Some(&mut iv), 0).1, c);
        wb[5] ^= 1;
        let mut k4 = 0usize;
        assert_eq!(
            import_key(
                aes,
                k,
                wrap.as_ptr(),
                &mut k4,
                ptr::null_mut(),
                0,
                wb.as_mut_ptr(),
                24,
                0
            ),
            Some(STATUS_UNSUCCESSFUL)
        );
        let mut d = 0usize;
        assert_eq!(duplicate_key(k3, &mut d, ptr::null_mut(), 0, 0), Some(0));
        let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
            .try_into()
            .unwrap();
        assert_eq!(enc(d, &pt, Some(&mut iv), 0).1, c);
        for x in [k2, k3, d] {
            assert_eq!(destroy_key(x), Some(0));
        }
        // ECB rejects an IV; Wine-only calls on our key
        let mut ecb = w("ChainingModeECB");
        let cm = w("ChainingMode");
        assert_eq!(
            set_property(k, cm.as_ptr(), ecb.as_mut_ptr().cast(), 32, 0),
            Some(0)
        );
        let mut iv = [0u8; 16];
        assert_eq!(enc(k, &pt, Some(&mut iv), 0).0, STATUS_INVALID_PARAMETER);
        let (s, c) = enc(k, &pt[..16], None, 0);
        assert_eq!((s, c), (0, unhex("3ad77bb40d7a3660a89ecaf32466ef97")));
        assert_eq!(
            sign_hash(
                k,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0
            ),
            Some(STATUS_NOT_SUPPORTED)
        );
        assert_eq!(destroy_key(k), Some(0));
    }
    close(aes);
}

#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn aes_gcm() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    let mut gcm = w("ChainingModeGCM");
    unsafe { set_property(aes, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0) };
    // GCM spec test case 4 (AES-128, 96-bit IV, AAD)
    let k = gen_key(aes, &unhex("feffe9928665731c6d6a8f9467308308")).unwrap();
    let mut nonce = unhex("cafebabefacedbaddecaf888");
    let mut aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
    let mut pt = unhex(
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
    );
    let mut tag = [0u8; 16];
    let tp = tag.as_mut_ptr();
    let mut info = AuthInfo {
        cb_size: size_of::<AuthInfo>() as u32,
        version: 1,
        nonce: nonce.as_mut_ptr(),
        cb_nonce: 12,
        auth_data: aad.as_mut_ptr(),
        cb_auth_data: aad.len() as u32,
        tag: tp,
        cb_tag: 16,
        mac_context: ptr::null_mut(),
        cb_mac_context: 0,
        cb_aad: 0,
        cb_data: 0,
        flags: 0,
    };
    let mut ct = vec![0u8; pt.len()];
    let mut r = 0u32;
    let ip: *mut c_void = (&raw mut info).cast();
    unsafe {
        assert_eq!(
            encrypt(
                k,
                pt.as_mut_ptr(),
                pt.len() as u32,
                ip,
                ptr::null_mut(),
                0,
                ct.as_mut_ptr(),
                ct.len() as u32,
                &mut r,
                0
            ),
            Some(0)
        );
    }
    assert_eq!(
        ct,
        unhex(
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091"
        )
    );
    assert_eq!(
        unsafe { core::slice::from_raw_parts(tp, 16) }.to_vec(),
        unhex("5bc94fbc3221a5db94fae95ae7121a47")
    );
    let mut back = vec![0u8; pt.len()];
    unsafe {
        assert_eq!(
            decrypt(
                k,
                ct.as_mut_ptr(),
                ct.len() as u32,
                ip,
                ptr::null_mut(),
                0,
                back.as_mut_ptr(),
                back.len() as u32,
                &mut r,
                0
            ),
            Some(0)
        );
    }
    assert_eq!(back, pt);
    unsafe { *tp.add(3) ^= 1 };
    unsafe {
        assert_eq!(
            decrypt(
                k,
                ct.as_mut_ptr(),
                ct.len() as u32,
                ip,
                ptr::null_mut(),
                0,
                back.as_mut_ptr(),
                back.len() as u32,
                &mut r,
                0
            ),
            Some(STATUS_AUTH_TAG_MISMATCH)
        );
    }
    assert!(
        back.iter().all(|&b| b == 0),
        "no unauthenticated plaintext on a tag mismatch"
    );
    unsafe { (*ip.cast::<AuthInfo>()).cb_tag = 11 };
    unsafe {
        assert_eq!(
            encrypt(
                k,
                pt.as_mut_ptr(),
                4,
                ip,
                ptr::null_mut(),
                0,
                ct.as_mut_ptr(),
                4,
                &mut r,
                0
            ),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(
            encrypt(
                k,
                pt.as_mut_ptr(),
                4,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                ct.as_mut_ptr(),
                4,
                &mut r,
                0
            ),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(destroy_key(k), Some(0));
    }
    close(aes);
}

/// One GCM call on `k` over `data` with `info` (in/out), into a fresh buffer.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
fn gcm_call(k: usize, enc: bool, info: &mut AuthInfo, data: &[u8]) -> (i32, Vec<u8>) {
    let mut inp = data.to_vec();
    let mut out = vec![0xa5u8; data.len()];
    let mut r = 0u32;
    let ip: *mut c_void = (info as *mut AuthInfo).cast();
    let f = if enc { encrypt } else { decrypt };
    let s = unsafe {
        f(
            k,
            inp.as_mut_ptr(),
            inp.len() as u32,
            ip,
            ptr::null_mut(),
            0,
            out.as_mut_ptr(),
            out.len() as u32,
            &mut r,
            0,
        )
    }
    .unwrap();
    (s, out)
}

#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn aes_gcm_chained_calls() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    let mut gcm = w("ChainingModeGCM");
    unsafe { set_property(aes, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0) };
    let k = gen_key(aes, &unhex("feffe9928665731c6d6a8f9467308308")).unwrap();
    let mut nonce = unhex("cafebabefacedbaddecaf888");
    let mut aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
    let pt: Vec<u8> = (0..200u32).map(|i| (i * 7 + 3) as u8).collect();
    // the tag is written by the exports through info.tag: every access goes through that pointer
    let tp: *mut [u8; 16] = Box::into_raw(Box::new([0u8; 16]));
    let mut mac = [0u8; 16];
    let mut info = AuthInfo {
        cb_size: size_of::<AuthInfo>() as u32,
        version: 1,
        nonce: nonce.as_mut_ptr(),
        cb_nonce: 12,
        auth_data: aad.as_mut_ptr(),
        cb_auth_data: aad.len() as u32,
        tag: tp.cast(),
        cb_tag: 16,
        mac_context: ptr::null_mut(),
        cb_mac_context: 0,
        cb_aad: 0,
        cb_data: 0,
        flags: 0,
    };
    // the one-shot reference (the GCM spec case 4 prefix is checked in aes_gcm)
    let (s, ct) = gcm_call(k, true, &mut info, &pt);
    assert_eq!(s, 0);
    let want_tag = unsafe { *tp };
    for (cuts, aad_on) in [
        (vec![], true),
        (vec![64], true),
        (vec![16, 32, 48, 160], true),
        (vec![0, 16, 192], false),
        (vec![96], false),
    ] {
        let aad_len = if aad_on { aad.len() as u32 } else { 0 };
        let mut parts = vec![0];
        parts.extend(&cuts);
        parts.push(pt.len());
        let mut reference_tag = want_tag;
        if !aad_on {
            info.cb_auth_data = 0;
            info.flags = 0;
            let (s, _) = gcm_call(k, true, &mut info, &pt);
            assert_eq!(s, 0);
            reference_tag = unsafe { *tp };
        }
        for enc in [true, false] {
            info.mac_context = mac.as_mut_ptr();
            info.cb_mac_context = 16;
            info.cb_auth_data = aad_len;
            info.flags = 0;
            info.cb_aad = 0;
            info.cb_data = 0;
            if !enc {
                unsafe { *tp = reference_tag };
            }
            let mut got = Vec::new();
            for i in 0..parts.len() - 1 {
                let last = i == parts.len() - 2;
                if last {
                    info.flags &= !AUTH_CHAIN_CALLS;
                } else {
                    info.flags |= AUTH_CHAIN_CALLS;
                }
                let src = if enc { &pt } else { &ct };
                let (s, out) = gcm_call(k, enc, &mut info, &src[parts[i]..parts[i + 1]]);
                assert_eq!(s, 0, "cuts {cuts:?} enc {enc} part {i}");
                got.extend(out);
                if !last {
                    assert_eq!(info.flags & AUTH_IN_PROGRESS, AUTH_IN_PROGRESS);
                    assert_eq!(info.cb_data, parts[i + 1] as u64);
                    assert_eq!(info.cb_aad, aad_len);
                }
            }
            assert_eq!(info.flags & AUTH_IN_PROGRESS, 0, "closed");
            assert_eq!(mac, [0; 16], "no GHASH state left behind");
            if enc {
                assert_eq!(got, ct, "cuts {cuts:?}: chained ciphertext = one-shot");
                assert_eq!(
                    unsafe { *tp },
                    reference_tag,
                    "cuts {cuts:?}: chained tag = one-shot"
                );
            } else {
                assert_eq!(got, pt, "cuts {cuts:?}: chained plaintext");
            }
        }
        info.cb_auth_data = aad.len() as u32;
    }
    // a bad tag on the last part: that part is wiped, the status says so
    info.cb_auth_data = aad.len() as u32;
    info.flags = AUTH_CHAIN_CALLS;
    info.cb_data = 0;
    let (s, first) = gcm_call(k, false, &mut info, &ct[..64]);
    assert_eq!((s, &first[..]), (0, &pt[..64]));
    unsafe {
        *tp = want_tag;
        (*tp)[0] ^= 1;
    }
    info.flags &= !AUTH_CHAIN_CALLS;
    let (s, rest) = gcm_call(k, false, &mut info, &ct[64..]);
    assert_eq!(s, STATUS_AUTH_TAG_MISMATCH);
    assert!(rest.iter().all(|&b| b == 0));
    assert_eq!(info.flags & AUTH_IN_PROGRESS, 0);
    // argument checks: a part that is not whole blocks, a missing or short MAC context
    info.flags = AUTH_CHAIN_CALLS;
    info.cb_data = 0;
    assert_eq!(
        gcm_call(k, true, &mut info, &pt[..20]).0,
        STATUS_INVALID_BUFFER_SIZE
    );
    assert_eq!(info.flags & AUTH_IN_PROGRESS, 0, "no state on an error");
    info.cb_mac_context = 15;
    assert_eq!(
        gcm_call(k, true, &mut info, &pt[..32]).0,
        STATUS_INVALID_PARAMETER
    );
    info.cb_mac_context = 16;
    info.mac_context = ptr::null_mut();
    assert_eq!(
        gcm_call(k, true, &mut info, &pt[..32]).0,
        STATUS_INVALID_PARAMETER
    );
    // an open message whose cbData is not whole blocks (the caller touched it)
    info.mac_context = mac.as_mut_ptr();
    info.flags = AUTH_IN_PROGRESS;
    info.cb_data = 17;
    assert_eq!(
        gcm_call(k, true, &mut info, &pt[..32]).0,
        STATUS_INVALID_PARAMETER
    );
    unsafe { assert_eq!(destroy_key(k), Some(0)) };
    drop(unsafe { Box::from_raw(tp) });
    close(aes);
}

#[test]
fn probes_dit_and_lock_free_properties() {
    // probe: reads and writes back every page and the last byte, leaving the data unchanged
    let mut buf: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let copy = buf.clone();
    unsafe {
        probe(buf.as_mut_ptr(), buf.len(), true);
        probe(buf.as_ptr(), 1, false);
        probe(ptr::null(), 5, true);
    }
    assert_eq!(buf, copy);
    // DIT is back to its previous value after every export that sets it
    let before = vmmate_crypto::Dit::active();
    let h = open("SHA256", 0);
    let mut o = 0usize;
    unsafe {
        assert_eq!(
            create_hash(h, &mut o, ptr::null_mut(), 0, ptr::null_mut(), 0, 0),
            Some(0)
        );
        assert_eq!(hash_data(o, buf.as_mut_ptr(), 100, 0), Some(0));
        assert_eq!(vmmate_crypto::Dit::active(), before);
        let mut d = [0u8; 32];
        assert_eq!(finish_hash(o, d.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(vmmate_crypto::Dit::active(), before);
        assert_eq!(destroy_hash(o), Some(0));
    }
    close(h);
    // key properties never take the key's lock (they write the caller's buffer): answered while
    // this thread holds it (a non-recursive mutex: the old code would deadlock here)
    if !AES_AVAILABLE {
        return;
    }
    let aes = open("AES", 0);
    let k = gen_key(aes, &[5; 24]).unwrap();
    let ko = unsafe { key_of(k) }.unwrap();
    let mut ecb = w("ChainingModeECB");
    let cm = w("ChainingMode");
    unsafe {
        assert_eq!(
            set_property(k, cm.as_ptr(), ecb.as_mut_ptr().cast(), 32, 0),
            Some(0)
        );
    }
    {
        let _held = ko.inner.lock().unwrap();
        let strength = w("KeyStrength");
        let mut v = [0u8; 64];
        let mut sz = 0u32;
        unsafe {
            assert_eq!(
                get_property(k, strength.as_ptr(), v.as_mut_ptr(), 4, &mut sz, 0),
                Some(0)
            );
            assert_eq!(u32::from_le_bytes(v[..4].try_into().unwrap()), 192);
            assert_eq!(
                get_property(k, cm.as_ptr(), v.as_mut_ptr(), 64, &mut sz, 0),
                Some(0)
            );
        }
        let name: Vec<u8> = ecb.iter().flat_map(|c| c.to_le_bytes()).collect();
        assert_eq!(&v[..name.len()], &name[..]);
    }
    assert_eq!(
        ko.inner.lock().unwrap().mode,
        Mode::Ecb,
        "mirror and state agree"
    );
    unsafe { assert_eq!(destroy_key(k), Some(0)) };
    close(aes);
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
fn wrap_export(k: usize, kek: usize) -> (i32, Vec<u8>) {
    let t = w("Rfc3565KeyWrapBlob");
    let mut out = [0u8; 40];
    let mut n = 0u32;
    let s = unsafe { export_key(k, kek, t.as_ptr(), out.as_mut_ptr(), 40, &mut n, 0) }.unwrap();
    (s, out[..n as usize].to_vec())
}

#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn aes_wrap_192_and_lock_order() {
    let aes = open("AES", 0);
    // RFC 3394 4.5: 192 bits of key data under a 256-bit KEK
    let kek = gen_key(
        aes,
        &unhex("000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F"),
    )
    .unwrap();
    let k = gen_key(
        aes,
        &unhex("00112233445566778899AABBCCDDEEFF0001020304050607"),
    )
    .unwrap();
    let (s, blob) = wrap_export(k, kek);
    assert_eq!(s, 0);
    assert_eq!(
        blob,
        unhex("A8F9BC1612C68B3FF6E6F4FBE30E71E4769C8B80A32CB8958CD5D17D6B254DA1")
    );
    let t = w("Rfc3565KeyWrapBlob");
    let mut b2 = blob.clone();
    let mut k2 = 0usize;
    unsafe {
        assert_eq!(
            import_key(
                aes,
                kek,
                t.as_ptr(),
                &mut k2,
                ptr::null_mut(),
                0,
                b2.as_mut_ptr(),
                32,
                0
            ),
            Some(0),
            "a wrapped AES-192 key imports"
        );
    }
    assert_eq!(unsafe { key_of(k2) }.unwrap().secret_len, 24);
    // 40-byte blob (a 256-bit key) and odd sizes
    for bad in [8u32, 16, 20, 28, 48] {
        let mut b = vec![0u8; bad as usize];
        let mut k3 = 0usize;
        unsafe {
            assert_eq!(
                import_key(
                    aes,
                    kek,
                    t.as_ptr(),
                    &mut k3,
                    ptr::null_mut(),
                    0,
                    b.as_mut_ptr(),
                    bad,
                    0
                ),
                Some(STATUS_INVALID_PARAMETER),
                "{bad}"
            );
        }
    }
    // A wraps B while B wraps A, on two threads: one lock order, no deadlock
    let (a, b) = (k, kek);
    let (tx, rx) = std::sync::mpsc::channel();
    for (x, y) in [(a, b), (b, a)] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for _ in 0..20_000 {
                assert_eq!(wrap_export(x, y).0, 0);
            }
            tx.send(()).unwrap();
        });
    }
    for _ in 0..2 {
        rx.recv_timeout(std::time::Duration::from_secs(60))
            .expect("A-wraps-B / B-wraps-A deadlocked");
    }
    // a key wrapping itself takes its one lock once
    assert_eq!(wrap_export(k, k).0, 0);
    unsafe {
        for x in [k, kek, k2] {
            assert_eq!(destroy_key(x), Some(0));
        }
    }
    close(aes);
}

#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn aes_gcm_auth_info_header() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    let mut gcm = w("ChainingModeGCM");
    unsafe { set_property(aes, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0) };
    let k = gen_key(aes, &[9; 16]).unwrap();
    let mut nonce = [1u8; 12];
    let tp: *mut [u8; 16] = Box::into_raw(Box::new([0u8; 16]));
    let mut info = AuthInfo {
        cb_size: size_of::<AuthInfo>() as u32,
        version: 1,
        nonce: nonce.as_mut_ptr(),
        cb_nonce: 12,
        auth_data: ptr::null_mut(),
        cb_auth_data: 0,
        tag: tp.cast(),
        cb_tag: 16,
        mac_context: ptr::null_mut(),
        cb_mac_context: 0,
        cb_aad: 0,
        cb_data: 0,
        flags: 0,
    };
    assert_eq!(gcm_call(k, true, &mut info, &[0; 32]).0, 0);
    info.version = 2;
    assert_eq!(
        gcm_call(k, true, &mut info, &[0; 32]).0,
        STATUS_INVALID_PARAMETER
    );
    info.version = 0;
    assert_eq!(
        gcm_call(k, false, &mut info, &[0; 32]).0,
        STATUS_INVALID_PARAMETER
    );
    info.version = 1;
    info.cb_size = size_of::<AuthInfo>() as u32 - 8;
    assert_eq!(
        gcm_call(k, true, &mut info, &[0; 32]).0,
        STATUS_INVALID_PARAMETER
    );
    info.cb_size = 0;
    assert_eq!(
        gcm_call(k, true, &mut info, &[0; 32]).0,
        STATUS_INVALID_PARAMETER
    );
    unsafe {
        assert_eq!(destroy_key(k), Some(0));
        drop(Box::from_raw(tp));
    }
    close(aes);
}

/// diff-fuzz bcrypt seed 3 cases 13238 and 19530: a non-reusable hash after BCryptFinishHash
/// "cannot be reused" (MSDN), so what a later finish, CAPI derivation or duplicate answers is ours to define:
/// ours restarts from a fresh state, so data hashed after the finish is hashed alone and a duplicate of the
/// finished hash finishes as the hash of nothing (Wine runs its digest on the finalised context instead; the
/// classifier's bcrypt-finished-hash rule excuses the bytes, the statuses are compared).
#[test]
fn difffuzz_s3_non_reusable_hash_after_finish() {
    let empty = unhex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    let abc = unhex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    let mut h = 0usize;
    let mut out = [0u8; 32];
    let mut msg = *b"abc";
    unsafe {
        assert_eq!(
            create_hash(
                SHA256_ALG,
                &mut h,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                0
            ),
            Some(0)
        );
        assert_eq!(hash_data(h, msg.as_mut_ptr(), 3, 0), Some(0));
        assert_eq!(finish_hash(h, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(out.to_vec(), abc);
        // case 19530: a duplicate made after the finish
        let mut d = 0usize;
        assert_eq!(duplicate_hash(h, &mut d, ptr::null_mut(), 0, 0), Some(0));
        assert_eq!(finish_hash(d, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(out.to_vec(), empty);
        // case 13238: data after the finish, then a finish
        assert_eq!(hash_data(h, msg.as_mut_ptr(), 3, 0), Some(0));
        assert_eq!(finish_hash(h, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(out.to_vec(), abc);
        assert_eq!(destroy_hash(d), Some(0));
        assert_eq!(destroy_hash(h), Some(0));
    }
}

/// diff-fuzz bcrypt seed 3: AES-192-GCM, which Windows serves (SymCrypt; upstream Wine since its
/// SymCrypt port) and the gnutls oracle refuses with STATUS_NOT_SUPPORTED (get_gnutls_cipher maps only 16- and
/// 32-byte GCM keys); and a GCM nonce that is not 96 bits (J0 = GHASH of the nonce, SP 800-38D 7.1), which the
/// gnutls oracle fails with STATUS_INTERNAL_ERROR. Vectors: the GCM spec's test cases 7, 8, 10 and 11.
#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn difffuzz_s3_aes192_gcm_and_non_96_bit_nonce() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    let mut gcm = w("ChainingModeGCM");
    unsafe { set_property(aes, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0) };
    let tp: *mut [u8; 16] = Box::into_raw(Box::new([0u8; 16]));
    let info = move |nonce: &mut [u8], aad: &mut [u8], cb_tag: u32| AuthInfo {
        cb_size: size_of::<AuthInfo>() as u32,
        version: 1,
        nonce: nonce.as_mut_ptr(),
        cb_nonce: nonce.len() as u32,
        auth_data: if aad.is_empty() {
            ptr::null_mut()
        } else {
            aad.as_mut_ptr()
        },
        cb_auth_data: aad.len() as u32,
        tag: tp.cast(),
        cb_tag,
        mac_context: ptr::null_mut(),
        cb_mac_context: 0,
        cb_aad: 0,
        cb_data: 0,
        flags: 0,
    };
    let tag = move |n: usize| unsafe { core::slice::from_raw_parts(tp.cast::<u8>(), n) }.to_vec();
    let zero = gen_key(aes, &[0; 24]).unwrap();
    // case 7: empty payload; case 8: one zero block
    let mut n0 = [0u8; 12];
    let mut ai = info(&mut n0, &mut [], 16);
    assert_eq!(gcm_call(zero, true, &mut ai, &[]).0, 0);
    assert_eq!(tag(16), unhex("cd33b28ac773f74ba00ed1f312572435"));
    let (s, c) = gcm_call(zero, true, &mut ai, &[0; 16]);
    assert_eq!((s, c), (0, unhex("98e7247c07f0fe411c267e4384b0f600")));
    assert_eq!(tag(16), unhex("2ff58d80033927ab8ef4d4587514f0fb"));
    // seed 3 case 3857: a 15-byte tag that does not match, no payload
    ai.cb_tag = 15;
    unsafe { (*tp)[0] ^= 1 };
    assert_eq!(
        gcm_call(zero, false, &mut ai, &[]).0,
        STATUS_AUTH_TAG_MISMATCH
    );
    let k = gen_key(
        aes,
        &unhex("feffe9928665731c6d6a8f9467308308feffe9928665731c"),
    )
    .unwrap();
    let pt = unhex(
        "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
    );
    let mut aad = unhex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
    // case 10: 96-bit nonce, AAD; a 15-byte tag is the 16-byte one cut short (seed 3 case 1723)
    let mut n12 = unhex("cafebabefacedbaddecaf888");
    let mut ai = info(&mut n12, &mut aad, 16);
    let (s, c) = gcm_call(k, true, &mut ai, &pt);
    assert_eq!(s, 0);
    assert_eq!(
        c,
        unhex(
            "3980ca0b3c00e841eb06fac4872a2757859e1ceaa6efd984628593b40ca1e19c7d773d00c144c525ac619d18c84a3f4718e2448b2fe324d9ccda2710"
        )
    );
    assert_eq!(tag(16), unhex("2519498e80f1478f37ba55bd6d27618c"));
    ai.cb_tag = 15;
    assert_eq!(gcm_call(k, true, &mut ai, &pt).0, 0);
    assert_eq!(tag(15), unhex("2519498e80f1478f37ba55bd6d2761"));
    assert_eq!(gcm_call(k, false, &mut ai, &c), (0, pt.clone()));
    // case 11: a 64-bit nonce (J0 from GHASH, as SymCrypt computes it)
    let mut n8 = unhex("cafebabefacedbad");
    let mut ai = info(&mut n8, &mut aad, 16);
    let (s, c) = gcm_call(k, true, &mut ai, &pt);
    assert_eq!(s, 0);
    assert_eq!(
        c,
        unhex(
            "0f10f599ae14a154ed24b36e25324db8c566632ef2bbb34f8347280fc4507057fddc29df9a471f75c66541d4d4dad1c9e93a19a58e8b473fa0f062f7"
        )
    );
    assert_eq!(tag(16), unhex("65dcc57fcf623a24094fcca40d3533f8"));
    assert_eq!(gcm_call(k, false, &mut ai, &c), (0, pt.clone()));
    unsafe {
        assert_eq!(destroy_key(k), Some(0));
        assert_eq!(destroy_key(zero), Some(0));
        drop(Box::from_raw(tp));
    }
    close(aes);
}

#[test]
fn pbkdf2_and_capi() {
    let mut pwd = *b"Password";
    let mut salt = *b"NaCl";
    let mut dk = [0u8; 64];
    unsafe {
        assert_eq!(
            derive_key_pbkdf2(
                HMAC_SHA256_ALG,
                pwd.as_mut_ptr(),
                8,
                salt.as_mut_ptr(),
                4,
                80000,
                dk.as_mut_ptr(),
                64,
                0
            ),
            Some(0)
        );
    }
    assert_eq!(
        dk.to_vec(),
        unhex(
            "4ddcd8f60b98be21830cee5ef22701f9641a4418d04c0414aeff08876b34ab56a1d425a1225833549adb841b51c9b3176a272bdebba1d078478f62b397f33c8d"
        )
    );
    unsafe {
        assert_eq!(
            derive_key_pbkdf2(
                HMAC_SHA256_ALG,
                pwd.as_mut_ptr(),
                8,
                salt.as_mut_ptr(),
                4,
                0,
                dk.as_mut_ptr(),
                64,
                0
            ),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(
            derive_key_pbkdf2(
                HMAC_SHA256_ALG,
                pwd.as_mut_ptr(),
                8,
                salt.as_mut_ptr(),
                4,
                1,
                dk.as_mut_ptr(),
                0,
                0
            ),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(
            derive_key_pbkdf2(
                0x8f1,
                pwd.as_mut_ptr(),
                8,
                salt.as_mut_ptr(),
                4,
                1,
                dk.as_mut_ptr(),
                16,
                0
            ),
            None,
            "a pseudo-handle we do not serve"
        );
    }
    // CryptDeriveKey expansion on SHA-1 (20 bytes) to 32 bytes is deterministic and starts with
    // H(0x36 pad ^ H(m))
    let mut hh = 0usize;
    let a = open("SHA1", 0);
    let mut key = [0u8; 32];
    unsafe {
        assert_eq!(
            create_hash(a, &mut hh, ptr::null_mut(), 0, ptr::null_mut(), 0, 0),
            Some(0)
        );
        let mut m = *b"abc";
        assert_eq!(hash_data(hh, m.as_mut_ptr(), 3, 0), Some(0));
        assert_eq!(derive_key_capi(hh, 0, key.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(
            derive_key_capi(hh, 0, key.as_mut_ptr(), 41, 0),
            Some(STATUS_INVALID_PARAMETER)
        );
        destroy_hash(hh);
    }
    let h = Hasher::digest(hash::Alg::Sha1, b"abc");
    let mut p1 = [0x36u8; 64];
    for i in 0..20 {
        p1[i] ^= h[i];
    }
    let x = Hasher::digest(hash::Alg::Sha1, &p1);
    assert_eq!(&key[..20], &x[..20]);
    close(a);
    // the RNG is Wine's (declined at open)
    let mut h = 0usize;
    let n = w("RNG");
    assert_eq!(
        unsafe { open_algorithm_provider(&mut h, n.as_ptr(), ptr::null(), 0) },
        None
    );
}

/// BC1, the diff-fuzz seed-3 "crash-oracle" class (426 cases): Wine's builtin bcrypt handed GnuTLS the
/// key's IV length as the CFB8 shift-register size, so a CFB call on a key without an IV (pbIV NULL on a fresh key;
/// seed 3 case 26 is AES-192, 212 bytes, BLOCK_PADDING) or with an IV of 0-15 bytes overflowed the stack buffers of
/// nettle_cfb8_encrypt (110 __stack_chk_fail aborts on 11-10) or spun in nettle_cfb8_decrypt. Ours: no IV is the
/// zero chaining value, as on Windows (SymCrypt, upstream Wine), and a CBC or CFB IV of any length but the block
/// (16) is STATUS_INVALID_PARAMETER after *pcbResult, in both directions.
#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn bc1_cfb8_without_iv_and_iv_lengths() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    let mut cfb = w("ChainingModeCFB");
    assert_eq!(
        unsafe { set_property(aes, cm.as_ptr(), cfb.as_mut_ptr().cast(), 32, 0) },
        Some(0)
    );
    // SP 800-38A F.3.7 CFB8-AES128.Encrypt, its first 16 bytes, through the export
    let key = unhex("2b7e151628aed2a6abf7158809cf4f3c");
    let k = gen_key(aes, &key).unwrap();
    let mut iv: [u8; 16] = unhex("000102030405060708090a0b0c0d0e0f")
        .try_into()
        .unwrap();
    assert_eq!(
        enc(
            k,
            &unhex("6bc1bee22e409f96e93d7e117393172a"),
            Some(&mut iv),
            0
        ),
        (0, unhex("3b79424c9c0dd436bace9e0ed4586a4f"))
    );
    assert_eq!(unsafe { destroy_key(k) }, Some(0));
    for klen in [16u8, 24, 32] {
        let secret: Vec<u8> = (1..=klen).collect();
        let m: Vec<u8> = (0..212u32).map(|i| (i * 7) as u8).collect();
        let k = gen_key(aes, &secret).unwrap();
        let (s, c) = enc(k, &m, None, BLOCK_PADDING);
        assert_eq!(
            (s, c.len()),
            (0, 224),
            "AES-{} CFB without an IV",
            u32::from(klen) * 8
        );
        let z = gen_key(aes, &secret).unwrap();
        let (_, cz) = enc(z, &m, Some(&mut [0u8; 16]), BLOCK_PADDING);
        assert_eq!(c, cz, "no IV on a fresh key is the zero IV");
        let d = gen_key(aes, &secret).unwrap();
        assert_eq!(dec(d, &c, None, BLOCK_PADDING), (0, m));
        for x in [k, z, d] {
            assert_eq!(unsafe { destroy_key(x) }, Some(0));
        }
    }
    for mode in ["ChainingModeCBC", "ChainingModeCFB"] {
        let mut mw = w(mode);
        assert_eq!(
            unsafe { set_property(aes, cm.as_ptr(), mw.as_mut_ptr().cast(), 32, 0) },
            Some(0)
        );
        let k = gen_key(aes, &key).unwrap();
        for ivl in [0u32, 1, 8, 15, 17, 32] {
            for e in [true, false] {
                let mut inp = [0x5au8; 32];
                let mut out = [0u8; 48];
                let mut iv = [0u8; 32];
                let mut r = 0xcccc_ccccu32;
                let f = if e { encrypt } else { decrypt };
                let s = unsafe {
                    f(
                        k,
                        inp.as_mut_ptr(),
                        32,
                        ptr::null_mut(),
                        iv.as_mut_ptr(),
                        ivl,
                        out.as_mut_ptr(),
                        48,
                        &mut r,
                        0,
                    )
                };
                assert_eq!(
                    (s, r),
                    (Some(STATUS_INVALID_PARAMETER), 32),
                    "{mode} iv {ivl} enc {e}"
                );
                assert_eq!(out, [0u8; 48], "{mode} iv {ivl} enc {e}: nothing written");
            }
        }
        assert_eq!(unsafe { destroy_key(k) }, Some(0));
    }
    close(aes);
}

/// BC2: the controller's default-on scope (VMMATE_BCRYPT_SERVE=aes,hash) serves AES and the hashes; RSA and
/// ECDSA providers are Wine's, as with the module off; `aes` alone narrows to AES; no narrowing serves everything.
#[test]
fn bc2_aes_scope() {
    use crate::obj::Kind;
    use vmmate_crypto::hash::Alg as H;
    let asym = [Kind::Rsa, Kind::RsaSign, Kind::EcdsaP256, Kind::EcdsaP384];
    let hashes = [
        Kind::Hash(H::Sha256),
        Kind::Hash(H::Sha512),
        Kind::Hash(H::Md5),
    ];
    for s in ["aes,hash", "hash, aes", "aes"] {
        assert!(scope_serves(Kind::Aes, Some(s)), "{s}");
        for k in asym {
            assert!(!scope_serves(k, Some(s)), "{s} {k:?}");
        }
        for k in hashes {
            assert_eq!(scope_serves(k, Some(s)), s != "aes", "{s} {k:?}");
        }
    }
    assert!(!scope_serves(Kind::Aes, Some("hash")));
    for k in asym.into_iter().chain(hashes).chain([Kind::Aes]) {
        assert!(scope_serves(k, None), "{k:?}");
    }
    // the pseudo-handles (BCRYPT_*_ALG_HANDLE) follow the same narrowing: under aes,hash the RSA, RSA_SIGN and
    // ECDSA ones are Wine's (classify answers OtherPseudo), the hash, HMAC and AES ones ours
    for (idx, ours) in [
        (14, false),
        (46, false),
        (47, false),
        (49, false),
        (2, true),
        (6, true),
        (13, true),
        (26, true),
        (30, true),
    ] {
        // the AES ones exist on the ARMv8 faces only (AES_AVAILABLE; the serve-x86 build has none)
        let Some((k, _, _)) = crate::obj::pseudo_entry(idx) else {
            assert!(!AES_AVAILABLE && (idx == 26 || idx == 30), "pseudo {idx}");
            continue;
        };
        assert_eq!(scope_serves(k, Some("aes,hash")), ours, "pseudo {idx}");
    }
}

/// BC3: the diff-fuzz seed 2 shapes that stood between the default flip and Wine (regress 65-70), with
/// Windows' answers. A non-NULL 0-byte IV on CBC/CFB with no data is STATUS_INVALID_PARAMETER with
/// *pcbResult 0 (MSDN BCryptEncrypt: the IV is BCRYPT_BLOCK_LENGTH bytes; BC1-patched Wine agrees). A GCM size
/// query (pbOutput NULL) whose dwInfoVersion is not 1 is STATUS_INVALID_PARAMETER before *pcbResult is written
/// (MSDN BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO; Wine never reads the version). BCRYPT_HASH_BLOCK_LENGTH answers
/// in a 5-byte buffer (Wine: STATUS_NOT_IMPLEMENTED).
#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn bc3_seed2_flip_blockers() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    for mode in ["ChainingModeCBC", "ChainingModeCFB"] {
        let mut mw = w(mode);
        unsafe { set_property(aes, cm.as_ptr(), mw.as_mut_ptr().cast(), 32, 0) };
        for klen in [16usize, 24, 32] {
            let k = gen_key(aes, &vec![3u8; klen]).unwrap();
            for e in [true, false] {
                let mut iv = [0u8; 16];
                let mut r = 0xcccc_ccccu32;
                let f = if e { encrypt } else { decrypt };
                let mut inp = [0u8; 1];
                let mut out = [0u8; 1];
                let s = unsafe {
                    f(
                        k,
                        inp.as_mut_ptr(),
                        0,
                        ptr::null_mut(),
                        iv.as_mut_ptr(),
                        0,
                        out.as_mut_ptr(),
                        0,
                        &mut r,
                        0,
                    )
                };
                assert_eq!(
                    (s, r),
                    (Some(STATUS_INVALID_PARAMETER), 0),
                    "{mode} {klen} enc {e}"
                );
            }
            assert_eq!(unsafe { destroy_key(k) }, Some(0));
        }
    }
    let mut gcm = w("ChainingModeGCM");
    unsafe { set_property(aes, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0) };
    for (klen, n, version, cb_nonce, with_iv) in [
        (16usize, 256u32, 209u32, 16u32, false),
        (24, 1, 216, 1, true),
    ] {
        let k = gen_key(aes, &vec![5u8; klen]).unwrap();
        let mut nonce = [1u8; 16];
        let mut tag = [0u8; 16];
        let mut info = AuthInfo {
            cb_size: size_of::<AuthInfo>() as u32,
            version,
            nonce: nonce.as_mut_ptr(),
            cb_nonce,
            auth_data: ptr::null_mut(),
            cb_auth_data: 0,
            tag: tag.as_mut_ptr(),
            cb_tag: 15,
            mac_context: ptr::null_mut(),
            cb_mac_context: 0,
            cb_aad: 0,
            cb_data: 0,
            flags: 0,
        };
        let mut inp = vec![7u8; n as usize];
        let mut iv = [0u8; 16];
        let (ivp, ivl) = if with_iv {
            (iv.as_mut_ptr(), 16)
        } else {
            (ptr::null_mut(), 0)
        };
        let mut r = 0xcccc_ccccu32;
        let s = unsafe {
            encrypt(
                k,
                inp.as_mut_ptr(),
                n,
                (&raw mut info).cast(),
                ivp,
                ivl,
                ptr::null_mut(),
                0,
                &mut r,
                0,
            )
        };
        assert_eq!(
            (s, r),
            (Some(STATUS_INVALID_PARAMETER), 0xcccc_cccc),
            "GCM v{version}"
        );
        assert_eq!(tag, [0u8; 16], "GCM v{version}: no tag written");
        assert_eq!(unsafe { destroy_key(k) }, Some(0));
    }
    // A size query (pbOutput NULL) answers before the IV checks, with *pcbResult written, as Wine
    // (BC1 patch included) does; Wine's tests (Windows-verified) also show *pcbResult written before the ECB IV
    // refusal when there is an output buffer
    for (mode, ivl, n, want) in [
        ("ChainingModeECB", 16u32, 16u32, 16u32),
        ("ChainingModeCBC", 15, 32, 32),
    ] {
        let mut mw = w(mode);
        unsafe { set_property(aes, cm.as_ptr(), mw.as_mut_ptr().cast(), 32, 0) };
        let k = gen_key(aes, &[4u8; 16]).unwrap();
        // Qt's schannel backend (qtlskey_schannel.cpp) sets the key's mode with cbInput = ARRAYSIZE (characters,
        // 16) rather than bytes: the value is read as a NUL-terminated string, as Windows does
        assert_eq!(
            unsafe { set_property(k, cm.as_ptr(), mw.as_mut_ptr().cast(), 16, 0) },
            Some(0)
        );
        let mut inp = [0u8; 32];
        let mut out = [0u8; 32];
        let mut iv = [0u8; 16];
        for with_out in [false, true] {
            let mut r = 0u32;
            let s = unsafe {
                encrypt(
                    k,
                    inp.as_mut_ptr(),
                    n,
                    ptr::null_mut(),
                    iv.as_mut_ptr(),
                    ivl,
                    if with_out {
                        out.as_mut_ptr()
                    } else {
                        ptr::null_mut()
                    },
                    if with_out { 32 } else { 0 },
                    &mut r,
                    0,
                )
            };
            let st = if with_out {
                STATUS_INVALID_PARAMETER
            } else {
                0
            };
            assert_eq!(
                (s, r),
                (Some(st), want),
                "{mode} iv {ivl} output {with_out}"
            );
        }
        assert_eq!(out, [0u8; 32]);
        assert_eq!(unsafe { destroy_key(k) }, Some(0));
    }
    close(aes);
    let sha = open("SHA512", 0);
    let bl = w("HashBlockLength");
    let mut buf = [0xccu8; 5];
    let mut sz = 0u32;
    assert_eq!(
        unsafe { get_property(sha, bl.as_ptr(), buf.as_mut_ptr(), 5, &mut sz, 0) },
        Some(0)
    );
    assert_eq!(
        (sz, u32::from_le_bytes(buf[..4].try_into().unwrap()), buf[4]),
        (4, 128, 0xcc)
    );
    close(sha);
}

/// BC3, diff-fuzz seed 2 case 8071 and seed 3 case 13238: a CAPI
/// derivation spends a non-reusable hash. Windows answers STATUS_INVALID_HANDLE for a second derivation and for
/// BCryptHashData(hash, NULL, 0) after it (Wine's tests/bcrypt.c test_DeriveKeyCapi, todo_wine on Wine; vector
/// "expect" there: SHA-1 of nothing); ours refuses FinishHash too and writes nothing. A duplicate of a spent hash
/// is spent; a reusable hash derives again.
#[test]
fn bc3b_capi_spends_a_non_reusable_hash() {
    let empty_sha1 = unhex("da39a3ee5e6b4b0d3255bfef95601890afd80709");
    let a = open("SHA1", 0);
    let mut key = [0xcdu8; 40];
    let mut m = *b"test";
    unsafe {
        let mut h = 0usize;
        assert_eq!(
            create_hash(a, &mut h, ptr::null_mut(), 0, ptr::null_mut(), 0, 0),
            Some(0)
        );
        assert_eq!(derive_key_capi(h, 0, key.as_mut_ptr(), 20, 0), Some(0));
        assert_eq!(key[..20].to_vec(), empty_sha1);
        key.fill(0xcd);
        assert_eq!(
            derive_key_capi(h, 0, key.as_mut_ptr(), 20, 0),
            Some(STATUS_INVALID_HANDLE)
        );
        assert_eq!(
            hash_data(h, ptr::null_mut(), 0, 0),
            Some(STATUS_INVALID_HANDLE)
        );
        assert_eq!(
            hash_data(h, m.as_mut_ptr(), 4, 0),
            Some(STATUS_INVALID_HANDLE)
        );
        assert_eq!(
            finish_hash(h, key.as_mut_ptr(), 20, 0),
            Some(STATUS_INVALID_HANDLE)
        );
        assert_eq!(key, [0xcd; 40], "nothing written");
        // the argument checks still come first (Wine's order, test_DeriveKeyCapi's 41-byte call)
        assert_eq!(
            derive_key_capi(h, 0, key.as_mut_ptr(), 41, 0),
            Some(STATUS_INVALID_PARAMETER)
        );
        assert_eq!(
            finish_hash(h, key.as_mut_ptr(), 21, 0),
            Some(STATUS_INVALID_PARAMETER)
        );
        let mut d = 0usize;
        assert_eq!(duplicate_hash(h, &mut d, ptr::null_mut(), 0, 0), Some(0));
        assert_eq!(
            hash_data(d, m.as_mut_ptr(), 4, 0),
            Some(STATUS_INVALID_HANDLE)
        );
        assert_eq!(destroy_hash(d), Some(0));
        assert_eq!(destroy_hash(h), Some(0));
        // reusable: the derivation restarts the hash, a second one gives the same key
        let mut r = 0usize;
        assert_eq!(
            create_hash(
                a,
                &mut r,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                REUSABLE_FLAG
            ),
            Some(0)
        );
        assert_eq!(derive_key_capi(r, 0, key.as_mut_ptr(), 20, 0), Some(0));
        assert_eq!(derive_key_capi(r, 0, key.as_mut_ptr(), 20, 0), Some(0));
        assert_eq!(key[..20].to_vec(), empty_sha1);
        assert_eq!(hash_data(r, m.as_mut_ptr(), 4, 0), Some(0));
        assert_eq!(destroy_hash(r), Some(0));
    }
    close(a);
}

/// BC3, diff-fuzz seed 1 cases 4766 and 5198, seed 2 case 12317: data hashed into a non-reusable hash after
/// BCryptFinishHash is hashed alone, HMAC keeps its key (known answers: FIPS 180-2 "abc"; HMAC-SHA256 with key
/// "key" over "The quick brown fox jumps over the lazy dog"). What Windows answers there is undocumented; this
/// pins that ours never produces a wrong digest of the data it was given.
#[test]
fn bc3b_data_after_a_finish_hashes_from_a_fresh_state() {
    let abc = unhex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    let fox_hmac = unhex("f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8");
    let mut out = [0u8; 32];
    let mut x = *b"x";
    let mut msg = *b"abc";
    let mut fox = *b"The quick brown fox jumps over the lazy dog";
    let mut k = *b"key";
    let hm = open("SHA256", HMAC_FLAG);
    unsafe {
        let mut h = 0usize;
        assert_eq!(
            create_hash(
                SHA256_ALG,
                &mut h,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                0
            ),
            Some(0)
        );
        assert_eq!(hash_data(h, x.as_mut_ptr(), 1, 0), Some(0));
        assert_eq!(finish_hash(h, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(hash_data(h, msg.as_mut_ptr(), 3, 0), Some(0));
        assert_eq!(finish_hash(h, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(out.to_vec(), abc);
        assert_eq!(destroy_hash(h), Some(0));
        let mut m = 0usize;
        assert_eq!(
            create_hash(hm, &mut m, ptr::null_mut(), 0, k.as_mut_ptr(), 3, 0),
            Some(0)
        );
        assert_eq!(hash_data(m, x.as_mut_ptr(), 1, 0), Some(0));
        assert_eq!(finish_hash(m, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(hash_data(m, fox.as_mut_ptr(), fox.len() as u32, 0), Some(0));
        assert_eq!(finish_hash(m, out.as_mut_ptr(), 32, 0), Some(0));
        assert_eq!(out.to_vec(), fox_hmac);
        assert_eq!(destroy_hash(m), Some(0));
    }
    close(hm);
}

/// BC3, diff-fuzz seed 1 case 11062: AES-192-GCM BCryptDecrypt with cbNonce 0 answers STATUS_INVALID_PARAMETER
/// (GCM needs an IV of at least one bit: NIST SP 800-38D 5.2.1.1; SymCryptGcmValidateParameters) after
/// *pcbResult, and writes nothing; the gnutls oracle refuses the key size first (bcrypt-gcm-aes192).
#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn bc3b_gcm_empty_nonce() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    let mut gcm = w("ChainingModeGCM");
    unsafe { set_property(aes, cm.as_ptr(), gcm.as_mut_ptr().cast(), 32, 0) };
    let mut nonce = [0u8; 12];
    let mut tag: [u8; 16];
    let mut inp = [0x11u8; 16];
    for len in [16usize, 24, 32] {
        let k = gen_key(aes, &vec![7u8; len]).unwrap();
        for enc in [false, true] {
            tag = [0xab; 16];
            let mut ai = AuthInfo {
                cb_size: size_of::<AuthInfo>() as u32,
                version: 1,
                nonce: nonce.as_mut_ptr(),
                cb_nonce: 0,
                auth_data: ptr::null_mut(),
                cb_auth_data: 0,
                tag: tag.as_mut_ptr(),
                cb_tag: 16,
                mac_context: ptr::null_mut(),
                cb_mac_context: 0,
                cb_aad: 0,
                cb_data: 0,
                flags: 0,
            };
            let mut out = [0xcdu8; 16];
            let mut got = 0xcccc_ccccu32;
            let f = if enc { encrypt } else { decrypt };
            let s = unsafe {
                f(
                    k,
                    inp.as_mut_ptr(),
                    16,
                    (&raw mut ai).cast(),
                    ptr::null_mut(),
                    0,
                    out.as_mut_ptr(),
                    16,
                    &mut got,
                    0,
                )
            };
            assert_eq!(
                (s, got, out, tag),
                (Some(STATUS_INVALID_PARAMETER), 16, [0xcd; 16], [0xab; 16]),
                "{len} {enc}: refused with nothing written but *pcbResult"
            );
            ai.cb_nonce = 12;
            let s = unsafe {
                f(
                    k,
                    inp.as_mut_ptr(),
                    16,
                    (&raw mut ai).cast(),
                    ptr::null_mut(),
                    0,
                    out.as_mut_ptr(),
                    16,
                    &mut got,
                    0,
                )
            };
            assert_ne!(
                s,
                Some(STATUS_INVALID_PARAMETER),
                "{len} {enc}: a 12-byte nonce is served"
            );
        }
        assert_eq!(unsafe { destroy_key(k) }, Some(0));
    }
    close(aes);
}

/// BC3 r7 (diff-fuzz seed 3 case 34136, regress 167 of the r7 run): CBC and CFB keep one chaining
/// value per direction, as Wine's gnutls handle does (gnutls_cipher_init gives a CIPHER_BLOCK cipher
/// separate ctx_enc and ctx_dec, each with its own IV state; AES-CBC and AES-CFB8 are CIPHER_BLOCK).
/// A decryption with no IV therefore does not move the chain of a later encryption with no IV; both
/// restart together only when the key's vector is reset (a new IV, or padding).
#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))] // AES is ARMv8-only (vmmate-crypto)
fn bc3_chain_per_direction() {
    let aes = open("AES", 0);
    let cm = w("ChainingMode");
    let pt: Vec<u8> = (0..64u8).collect();
    let ct_in: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(7) ^ 0x5a).collect();
    for mode in ["ChainingModeCBC", "ChainingModeCFB"] {
        let mut mw = w(mode);
        unsafe { set_property(aes, cm.as_ptr(), mw.as_mut_ptr().cast(), 32, 0) };
        for klen in [16usize, 24, 32] {
            let key = vec![9u8; klen];
            // the reference: a fresh key's first encryption, from a zero chain
            let k0 = gen_key(aes, &key).unwrap();
            let (_, want_e) = enc(k0, &pt, None, 0);
            let (_, want_e2) = enc(k0, &pt, None, 0);
            unsafe { destroy_key(k0) };
            let k0 = gen_key(aes, &key).unwrap();
            let (_, want_d) = dec(k0, &ct_in, None, 0);
            unsafe { destroy_key(k0) };
            // a decryption first, then an encryption, neither with an IV
            let k = gen_key(aes, &key).unwrap();
            let (s, _) = dec(k, &ct_in, None, 0);
            assert_eq!(s, 0);
            let (s, got) = enc(k, &pt, None, 0);
            assert_eq!(s, 0);
            assert_eq!(
                got, want_e,
                "{mode} k{klen}: the decryption left the encryption chain alone"
            );
            // and each direction still continues its own chain
            let (_, got2) = enc(k, &pt, None, 0);
            assert_eq!(
                got2, want_e2,
                "{mode} k{klen}: the encryption chain continues"
            );
            unsafe { destroy_key(k) };
            let k = gen_key(aes, &key).unwrap();
            let (_, _) = enc(k, &pt, None, 0);
            let (_, got) = dec(k, &ct_in, None, 0);
            assert_eq!(
                got, want_d,
                "{mode} k{klen}: the encryption left the decryption chain alone"
            );
            // an IV restarts both directions from it
            let mut iv = [4u8; 16];
            let (_, _) = enc(k, &pt, Some(&mut iv), 0);
            let kr = gen_key(aes, &key).unwrap();
            let mut iv2 = [4u8; 16];
            let (_, _) = enc(kr, &pt, Some(&mut iv2), 0);
            let (_, want) = dec(kr, &ct_in, Some(&mut iv2.clone()), 0);
            unsafe { destroy_key(kr) };
            let (_, got) = dec(k, &ct_in, Some(&mut iv.clone()), 0);
            assert_eq!(
                got, want,
                "{mode} k{klen}: an IV restarts the decryption chain"
            );
            unsafe { destroy_key(k) };
        }
    }
    close(aes);
}
