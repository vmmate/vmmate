//! Format 1 licence key cleaning, decoding, verification and display helpers.

use vmmate_update::crypto::{LICENCE_DOMAIN, PublicKey, der_from_raw};

const MAX_INPUT_BYTES: usize = 4096;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Which new versions a licence key includes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Versions {
    /// New versions up to and including this UTC day (days since 1970-01-01).
    Until(u16),
    /// Every new version.
    Lifetime,
}

/// A verified VMMate licence key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    /// Ten-byte scrambled order number.
    pub order: [u8; 10],
    /// UTC day of purchase (days since 1970-01-01).
    pub bought: u16,
    /// Which new versions are included.
    pub versions: Versions,
}

/// Why a key string was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// Missing, extra or invalid characters after cleaning.
    Incomplete,
    /// Signature did not verify, or version byte was invalid.
    NotGenuine,
    /// Key uses a newer format version or unknown kind/fields.
    NewerVersion,
}

impl Key {
    /// The order number formatted as four groups of four Crockford base32 characters.
    pub fn order_text(&self) -> String {
        let mut out = String::with_capacity(19);
        for (ci, chunk) in self.order.as_chunks::<5>().0.iter().enumerate() {
            let v = (u64::from(chunk[0]) << 32)
                | (u64::from(chunk[1]) << 24)
                | (u64::from(chunk[2]) << 16)
                | (u64::from(chunk[3]) << 8)
                | u64::from(chunk[4]);
            for i in 0..8 {
                if (ci > 0 && i == 0) || i == 4 {
                    out.push('-');
                }
                let idx = ((v >> (35 - i * 5)) & 0x1f) as usize;
                out.push(ALPHABET[idx] as char);
            }
        }
        out
    }

    /// Whether this key covers a release built on UTC `day`.
    pub fn covers(&self, day: u16) -> bool {
        match self.versions {
            Versions::Lifetime => true,
            Versions::Until(last) => day <= last,
        }
    }
}

fn is_dropped(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '\u{002D}'
                | '\u{00AD}'
                | '\u{2010}'..='\u{2015}'
                | '\u{2212}'
                | '\u{FE58}'
                | '\u{FE63}'
                | '\u{FF0D}'
                | '"'
                | '\''
                | '`'
                | '\u{2018}'..='\u{201F}'
                | '\u{00AB}'
                | '\u{00BB}'
                | '\u{2039}'
                | '\u{203A}'
                | '>'
                | '<'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn decode_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'H' => Some(b - b'A' + 10),
        b'J' | b'K' => Some(b - b'J' + 18),
        b'M' | b'N' => Some(b - b'M' + 20),
        b'P'..=b'T' => Some(b - b'P' + 22),
        b'V'..=b'Z' => Some(b - b'V' + 27),
        _ => None,
    }
}

/// Clean pasted key text into its 128 capital Crockford base32 characters.
///
/// Returns `None` if the input exceeds 4,096 bytes or does not yield 128 valid characters.
pub fn clean(text: &str) -> Option<String> {
    if text.len() > MAX_INPUT_BYTES {
        return None;
    }
    let mut out = String::with_capacity(134);
    for c in text.chars() {
        if is_dropped(c) {
            continue;
        }
        if !c.is_ascii() {
            return None;
        }
        let ch = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            u => u,
        };
        if decode_digit(ch as u8).is_none() || out.len() >= 134 {
            return None;
        }
        out.push(ch);
    }
    if out.len() == 134 && out.starts_with("VMMATE") {
        out.drain(..6);
    }
    if out.len() == 128 { Some(out) } else { None }
}

fn decode_base32_80(s: &str) -> Option<[u8; 80]> {
    let bytes = s.as_bytes();
    if bytes.len() != 128 {
        return None;
    }
    let mut out = [0u8; 80];
    for (chunk, dst) in bytes
        .as_chunks::<8>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<5>().0)
    {
        let mut v = 0u64;
        for &c in chunk {
            v = (v << 5) | u64::from(decode_digit(c)?);
        }
        dst[0] = (v >> 32) as u8;
        dst[1] = (v >> 24) as u8;
        dst[2] = (v >> 16) as u8;
        dst[3] = (v >> 8) as u8;
        dst[4] = v as u8;
    }
    Some(out)
}

/// Parse and verify a pasted licence key against `trusted` public keys.
pub fn read(text: &str, trusted: &[PublicKey]) -> Result<Key, KeyError> {
    let cleaned = clean(text).ok_or(KeyError::Incomplete)?;
    let bytes = decode_base32_80(&cleaned).ok_or(KeyError::Incomplete)?;

    match bytes[0] {
        1 => {}
        2..=15 => return Err(KeyError::NewerVersion),
        _ => return Err(KeyError::NotGenuine),
    }

    let raw_sig: &[u8; 64] = bytes[16..80].try_into().map_err(|_| KeyError::NotGenuine)?;
    let der = der_from_raw(raw_sig);
    if !trusted
        .iter()
        .any(|k| k.verify_for(LICENCE_DOMAIN, &bytes[..16], &der))
    {
        return Err(KeyError::NotGenuine);
    }

    let kind = bytes[1];
    let mut order = [0u8; 10];
    order.copy_from_slice(&bytes[2..12]);
    let bought = u16::from_be_bytes([bytes[12], bytes[13]]);
    let last = u16::from_be_bytes([bytes[14], bytes[15]]);
    let versions = match kind {
        1 if last >= bought => Versions::Until(last),
        2 if last == 0 => Versions::Lifetime,
        _ => return Err(KeyError::NewerVersion),
    };
    Ok(Key {
        order,
        bought,
        versions,
    })
}

pub(crate) fn civil_from_days(day: u16) -> (u32, u32, u32) {
    let z = u32::from(day) + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

/// Format a UTC day number (days since 1970-01-01) as e.g. `"March 14, 2028"`.
pub fn date_text(day: u16) -> String {
    let (year, month, dom) = civil_from_days(day);
    format!("{} {dom}, {year}", MONTHS[(month - 1) as usize])
}
