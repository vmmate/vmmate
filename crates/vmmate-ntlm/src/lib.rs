//! vmmate's NTLM helper (docs/designs/ntlm-helper.md): what Wine's msv1_0 needs from Samba's `ntlm_auth`,
//! written from [MS-NLMP]. `crypto`: MD4, MD5, HMAC-MD5, RC4. `msg`: the NTLMSSP messages and NTLMv2.
//! `helper`: the line protocol and the local-logon policy. `host`: the real host's inputs.

pub mod crypto;
pub mod helper;
pub mod host;
pub mod msg;
