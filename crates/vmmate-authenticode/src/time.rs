//! UTCTime and GeneralizedTime (DER: UTC, `Z`, seconds present) as seconds since 1970.

use crate::Error;
use crate::der::{self, Tlv};

/// Days from 1970-01-01 to the civil date (proleptic Gregorian).
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn parse(v: &Tlv<'_>) -> Result<i64, Error> {
    let bad = Error::Malformed("time");
    let s = v.body;
    let (year, rest) = match v.tag {
        der::UTC_TIME => {
            let yy = num(s.get(..2).ok_or(bad.clone())?)?;
            (if yy < 50 { 2000 + yy } else { 1900 + yy }, &s[2..])
        }
        der::GENERALIZED_TIME => (num(s.get(..4).ok_or(bad.clone())?)?, &s[4..]),
        _ => return Err(bad),
    };
    // MMDDHHMMSS, then optional fractional seconds (GeneralizedTime), then Z
    let (fields, tail) = (rest.get(..10).ok_or(bad.clone())?, &rest[10..]);
    let tail = match tail {
        [b'.', f @ ..] if v.tag == der::GENERALIZED_TIME => {
            let n = f.iter().take_while(|b| b.is_ascii_digit()).count();
            if n == 0 {
                return Err(bad);
            }
            &f[n..]
        }
        t => t,
    };
    if tail != b"Z" {
        return Err(bad);
    }
    let f = |i: usize| num(&fields[i..i + 2]);
    let (mo, d, h, mi, se) = (f(0)?, f(2)?, f(4)?, f(6)?, f(8)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return Err(bad);
    }
    Ok(days(year, mo, d) * 86_400 + h * 3600 + mi * 60 + se)
}

fn num(b: &[u8]) -> Result<i64, Error> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return Err(Error::Malformed("time"));
    }
    Ok(b.iter().fold(0i64, |a, &x| a * 10 + i64::from(x - b'0')))
}
