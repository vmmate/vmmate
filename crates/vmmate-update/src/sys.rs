//! The few base-macOS C APIs the updater uses (CoreFoundation, Security, CommonCrypto,
//! libcompression, libz) and small helpers around them.
//!
//! Only the hex and version helpers and SHA-256 are portable; the C APIs are in `macos` and
//! re-exported here. Elsewhere SHA-256 is the plain Rust `sha256` module (on macOS it is built
//! only for the test that checks it against CommonCrypto).

use std::io::Read;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(any(test, not(target_os = "macos")))]
mod sha256;
#[cfg(not(target_os = "macos"))]
pub use sha256::Sha256;

/// SHA-256 of a byte slice.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finish()
}

/// SHA-256 and length of everything `r` yields.
pub fn sha256_reader(r: &mut impl Read) -> std::io::Result<([u8; 32], u64)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        h.update(&buf[..n]);
    }
    Ok((h.finish(), total))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Lowercase or uppercase hex to bytes (even length, hex digits only).
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

pub fn parse_major_minor(s: &str) -> Option<(u32, u32)> {
    let mut it = s.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().map_or(Some(0), |m| m.parse().ok())?;
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_and_version_helpers() {
        assert_eq!(unhex("00ff10").unwrap(), vec![0, 255, 16]);
        assert!(unhex("0").is_none() && unhex("zz").is_none());
        assert_eq!(hex(&[0, 255, 16]), "00ff10");
        assert_eq!(parse_major_minor("27.2.1"), Some((27, 2)));
        assert_eq!(parse_major_minor("28"), Some((28, 0)));
    }

    #[test]
    fn sha256_known_answers() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let (h, n) = sha256_reader(&mut &vec![b'a'; 1_000_000][..]).unwrap();
        assert_eq!(n, 1_000_000);
        assert_eq!(
            hex(&h),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    /// The plain Rust SHA-256 the Linux build uses agrees with CommonCrypto, for every length
    /// around the block and padding boundaries and in split updates.
    #[test]
    fn portable_sha256_matches_the_system_one() {
        let data: Vec<u8> = (0..300u32).map(|i| (i * 31 + 7) as u8).collect();
        for n in 0..data.len() {
            let mut p = sha256::Sha256::new();
            let (a, b) = data[..n].split_at(n / 3);
            p.update(a);
            p.update(b);
            assert_eq!(p.finish(), sha256(&data[..n]), "length {n}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn crc_and_macos_version() {
        assert_eq!(crc32_update(0, b"123456789"), 0xcbf4_3926);
        assert!(macos_version().is_some());
    }
}
