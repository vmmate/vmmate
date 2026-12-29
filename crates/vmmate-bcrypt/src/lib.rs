// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bcrypt/LICENSE)
//! vmmate's bcrypt.dll (docs/designs/crypto-bcrypt.md).
//!
//! Rust (vmmate-crypto) serves the algorithm providers MD5, SHA1, SHA256, SHA384, SHA512 (plain and
//! HMAC) and AES (ECB, CBC, CFB8, GCM), on the aarch64 and ARM64EC faces: their hashes, keys,
//! `BCryptHash`, `BCryptDeriveKeyPBKDF2`, `BCryptDeriveKeyCapi`. RSA, RSA_SIGN, ECDSA_P256 and
//! ECDSA_P384 handles are ours too, for one job (`asym`): public blobs import as our
//! keys and `BCryptVerifySignature` on them runs vmmate-crypto (RSA PKCS#1 v1.5 / PSS, ECDSA);
//! everything else on them (private keys, generation, signing, encryption, export) is Wine's through
//! shadow handles. Every other algorithm (ECDH, DH, DSA, generic ECDSA, 3DES, RC4, MD2, MD4, PBKDF2
//! keys) is opened by Wine's copy (`bcrypt_wine.dll`): its handles are Wine's and every call on them
//! declines to Wine.
//!
//! The AES and SHA kernels (vmmate-crypto arm.rs) use FEAT_AES, FEAT_PMULL, FEAT_SHA1/SHA256/SHA512 and
//! FEAT_SHA3 unconditionally, with no run-time detection: M1 is the floor and every Apple Silicon core has them.
//! By default the controller narrows the module to AES and the hashes (`VMMATE_BCRYPT_SERVE=aes,hash`, BC2,
//! docs/designs/crypto-bcrypt.md §12); PBKDF2 and CAPI derivation ride the hash class (their HMAC handle).
//!
//! Our objects carry their own magic words, so Wine's functions answer `STATUS_INVALID_HANDLE`
//! for them and ours decline for Wine's (see [`obj`]). A call on one of our handles that only
//! Wine implements goes to Wine with a stand-in Wine handle (see [`imp`]). Behaviour reference:
//! Microsoft's CNG documentation and Wine's `dlls/bcrypt` with its conformance tests (the oracle
//! the winetest A/B runs).

#![allow(
    clippy::too_many_arguments,
    reason = "the exports have bcrypt's signatures"
)]

use core::ffi::c_void;

mod asym;
mod imp;
pub mod obj;
mod sys;

vmmate_modrt::exports! {
    module BCRYPT = "bcrypt";
    fn BCryptOpenAlgorithmProvider(handle: *mut usize, id: *const u16, implementation: *const u16, flags: u32) -> i32
        => imp::open_algorithm_provider;
    fn BCryptCloseAlgorithmProvider(handle: usize, flags: u32) -> i32
        => imp::close_algorithm_provider;
    fn BCryptGetProperty(handle: usize, prop: *const u16, buf: *mut u8, count: u32, res: *mut u32, flags: u32) -> i32
        => imp::get_property;
    fn BCryptSetProperty(handle: usize, prop: *const u16, value: *mut u8, size: u32, flags: u32) -> i32
        => imp::set_property;
    fn BCryptCreateHash(alg: usize, ret: *mut usize, object: *mut u8, object_len: u32, secret: *mut u8, secret_len: u32, flags: u32) -> i32
        => imp::create_hash;
    fn BCryptHashData(hash: usize, input: *mut u8, size: u32, flags: u32) -> i32
        => imp::hash_data;
    fn BCryptFinishHash(hash: usize, output: *mut u8, size: u32, flags: u32) -> i32
        => imp::finish_hash;
    fn BCryptDuplicateHash(hash: usize, copy: *mut usize, object: *mut u8, object_len: u32, flags: u32) -> i32
        => imp::duplicate_hash;
    fn BCryptDestroyHash(hash: usize) -> i32
        => imp::destroy_hash;
    fn BCryptHash(alg: usize, secret: *mut u8, secret_len: u32, input: *mut u8, input_len: u32, output: *mut u8, output_len: u32) -> i32
        => imp::hash, verify imp::verify_hash;
    fn BCryptDeriveKeyPBKDF2(alg: usize, pwd: *mut u8, pwd_len: u32, salt: *mut u8, salt_len: u32, iterations: u64, dk: *mut u8, dk_len: u32, flags: u32) -> i32
        => imp::derive_key_pbkdf2, verify imp::verify_pbkdf2;
    fn BCryptDeriveKeyCapi(hash: usize, halg: usize, key: *mut u8, key_len: u32, flags: u32) -> i32
        => imp::derive_key_capi;
    fn BCryptGenerateSymmetricKey(alg: usize, ret: *mut usize, object: *mut u8, object_len: u32, secret: *mut u8, secret_len: u32, flags: u32) -> i32
        => imp::generate_symmetric_key;
    fn BCryptImportKey(alg: usize, decrypt_key: usize, ty: *const u16, ret: *mut usize, object: *mut u8, object_len: u32, input: *mut u8, input_len: u32, flags: u32) -> i32
        => imp::import_key;
    fn BCryptExportKey(key: usize, encrypt_key: usize, ty: *const u16, output: *mut u8, output_len: u32, size: *mut u32, flags: u32) -> i32
        => imp::export_key;
    fn BCryptDuplicateKey(key: usize, copy: *mut usize, object: *mut u8, object_len: u32, flags: u32) -> i32
        => imp::duplicate_key;
    fn BCryptDestroyKey(key: usize) -> i32
        => imp::destroy_key;
    fn BCryptEncrypt(key: usize, input: *mut u8, input_len: u32, padding: *mut c_void, iv: *mut u8, iv_len: u32, output: *mut u8, output_len: u32, ret_len: *mut u32, flags: u32) -> i32
        => imp::encrypt;
    fn BCryptDecrypt(key: usize, input: *mut u8, input_len: u32, padding: *mut c_void, iv: *mut u8, iv_len: u32, output: *mut u8, output_len: u32, ret_len: *mut u32, flags: u32) -> i32
        => imp::decrypt;
    fn BCryptGenerateKeyPair(alg: usize, ret: *mut usize, key_len: u32, flags: u32) -> i32
        => imp::generate_key_pair;
    fn BCryptImportKeyPair(alg: usize, decrypt_key: usize, ty: *const u16, ret: *mut usize, input: *mut u8, input_len: u32, flags: u32) -> i32
        => imp::import_key_pair;
    fn BCryptSignHash(key: usize, padding: *mut c_void, input: *mut u8, input_len: u32, output: *mut u8, output_len: u32, ret_len: *mut u32, flags: u32) -> i32
        => imp::sign_hash;
    fn BCryptVerifySignature(key: usize, padding: *mut c_void, hash: *mut u8, hash_len: u32, sig: *mut u8, sig_len: u32, flags: u32) -> i32
        => imp::verify_signature;
    fn BCryptFinalizeKeyPair(key: usize, flags: u32) -> i32
        => imp::finalize_key_pair;
    fn BCryptSecretAgreement(privkey: usize, pubkey: usize, ret: *mut usize, flags: u32) -> i32
        => imp::secret_agreement;
    fn BCryptKeyDerivation(key: usize, desc: *mut c_void, output: *mut u8, output_len: u32, ret_len: *mut u32, flags: u32) -> i32
        => imp::key_derivation;
}
