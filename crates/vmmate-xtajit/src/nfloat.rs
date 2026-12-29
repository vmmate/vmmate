//! Floating-point conversions of the CRTs' printf family (`%f %e %E %g %G %a %A`) for
//! [`crate::ncrt`]: exact decimal expansion of the double, then the C standard's layout.
//!
//! Our own code (native-dlls.md section 7). Sources:
//! - the C standard's definitions of the conversions (`%f`: [-]ddd.ddd with the precision's
//!   digits; `%e`: d.ddde±dd; `%g`: `%e` when the exponent X < -4 or X >= P, else `%f` with
//!   P-1-X digits, trailing zeros removed without `#`; `%a`: hexadecimal significand and a
//!   binary exponent) and Microsoft Learn's "Format specification syntax" (the exponent has at
//!   least three digits in msvcrt-era CRTs and in ucrtbase with the legacy option, two
//!   otherwise; `l` and `L` mean double);
//! - black-box observation of the engine's x86 CRTs with bindings off (`fobs.c` in the lane
//!   tools: 2,303 fixed and 4,000 random conversions per DLL, all reproduced): the digits are
//!   the exact decimal value of the double rounded half away from zero; `%a` prints all 13
//!   hexadecimal digits without a precision, rounds half up (a carry goes into the leading
//!   digit, `0x2.000p+1023`), prints subnormals as `0x0.xxxp-1022` and zero as `0x0.0p+0`.
//!
//! Infinities and NaNs are left to the x86 code (their spellings differ by CRT and option),
//! as is a left-justified `%a` (the engine pads it before the exponent).

/// An unsigned big integer, 32-bit limbs, least significant first.
struct Big(Vec<u32>);

impl Big {
    fn from_u64(v: u64) -> Big {
        let mut b = Big(vec![v as u32, (v >> 32) as u32]);
        b.trim();
        b
    }
    fn trim(&mut self) {
        while self.0.last() == Some(&0) {
            self.0.pop();
        }
    }
    fn mul_small(&mut self, m: u32) {
        let mut carry = 0u64;
        for l in self.0.iter_mut() {
            let v = *l as u64 * m as u64 + carry;
            *l = v as u32;
            carry = v >> 32;
        }
        if carry != 0 {
            self.0.push(carry as u32);
        }
    }
    fn mul_pow10(&mut self, mut k: u32) {
        while k >= 9 {
            self.mul_small(1_000_000_000);
            k -= 9;
        }
        if k > 0 {
            self.mul_small(10u32.pow(k));
        }
    }
    /// Divides in place, returns the remainder.
    fn div_small(&mut self, d: u32) -> u32 {
        let mut rem = 0u64;
        for l in self.0.iter_mut().rev() {
            let v = rem << 32 | *l as u64;
            *l = (v / d as u64) as u32;
            rem = v % d as u64;
        }
        self.trim();
        rem as u32
    }
    fn div_pow10(&mut self, mut k: u32) {
        while k >= 9 {
            self.div_small(1_000_000_000);
            k -= 9;
        }
        if k > 0 {
            self.div_small(10u32.pow(k));
        }
    }
    fn shl(&mut self, n: u32) {
        let (w, b) = ((n / 32) as usize, n % 32);
        if b != 0 {
            let mut carry = 0u32;
            for l in self.0.iter_mut() {
                let v = *l;
                *l = v << b | carry;
                carry = v >> (32 - b);
            }
            if carry != 0 {
                self.0.push(carry);
            }
        }
        if w != 0 && !self.0.is_empty() {
            self.0.splice(0..0, std::iter::repeat_n(0, w));
        }
    }
    fn shr(&mut self, n: u32) {
        let (w, b) = ((n / 32) as usize, n % 32);
        if w >= self.0.len() {
            self.0.clear();
            return;
        }
        self.0.drain(0..w);
        if b != 0 {
            let mut carry = 0u32;
            for l in self.0.iter_mut().rev() {
                let v = *l;
                *l = v >> b | carry;
                carry = v << (32 - b);
            }
        }
        self.trim();
    }
    fn add(&mut self, o: &Big) {
        if self.0.len() < o.0.len() {
            self.0.resize(o.0.len(), 0);
        }
        let mut carry = 0u64;
        for (i, l) in self.0.iter_mut().enumerate() {
            let v = *l as u64 + *o.0.get(i).unwrap_or(&0) as u64 + carry;
            *l = v as u32;
            carry = v >> 32;
        }
        if carry != 0 {
            self.0.push(carry as u32);
        }
    }
    /// Decimal digits (at least "0").
    fn decimal(mut self) -> Vec<u8> {
        let mut chunks = Vec::new();
        while !self.0.is_empty() {
            chunks.push(self.div_small(1_000_000_000));
        }
        let mut s = Vec::new();
        match chunks.pop() {
            None => s.push(b'0'),
            Some(top) => {
                s.extend_from_slice(top.to_string().as_bytes());
                for c in chunks.iter().rev() {
                    s.extend_from_slice(format!("{c:09}").as_bytes());
                }
            }
        }
        s
    }
}

/// The decimal digits of `m * 2^e * 10^p` rounded half up: 128-bit arithmetic when every
/// intermediate fits (the common magnitudes and precisions), else the big integers.
fn scaled_dec(m: u64, e: i32, p: i32) -> Vec<u8> {
    if let Some(v) = scaled_u128(m, e, p) {
        return v.to_string().into_bytes();
    }
    scaled(m, e, p).decimal()
}

fn scaled_u128(m: u64, e: i32, p: i32) -> Option<u128> {
    let mut num = m as u128;
    if e > 0 {
        if e >= 75 {
            return None;
        }
        num <<= e;
    }
    if p > 0 {
        num = num.checked_mul(10u128.checked_pow(p as u32)?)?;
    }
    let de = (-e).max(0) as u32;
    let d10 = if p < 0 {
        10u128.checked_pow((-p) as u32)?
    } else {
        1
    };
    if de == 0 && d10 == 1 {
        return Some(num);
    }
    if de > 120 {
        return None;
    }
    // floor((2 num + D) / 2D), D = 2^de d10
    let d = d10.checked_shl(de).filter(|v| v >> de == d10)?;
    let two_d = d.checked_mul(2)?;
    Some(num.checked_mul(2)?.checked_add(d)? / two_d)
}

/// `m * 2^e * 10^p` rounded half up to an integer.
fn scaled(m: u64, e: i32, p: i32) -> Big {
    let mut num = Big::from_u64(m);
    if e > 0 {
        num.shl(e as u32);
    }
    if p > 0 {
        num.mul_pow10(p as u32);
    }
    let (de, dp) = ((-e).max(0) as u32, (-p).max(0) as u32);
    if de == 0 && dp == 0 {
        return num;
    }
    // floor((2 num + D) / 2D) with D = 2^de 10^dp, as successive floor divisions
    let mut d = Big::from_u64(1);
    d.shl(de);
    d.mul_pow10(dp);
    num.shl(1);
    num.add(&d);
    num.shr(de + 1);
    num.div_pow10(dp);
    num
}

/// The finite, nonzero |x| as `m * 2^e` (m an integer).
fn parts(bits: u64) -> (u64, i32) {
    let ex = ((bits >> 52) & 0x7ff) as i32;
    let frac = bits & ((1 << 52) - 1);
    if ex == 0 {
        (frac, -1074)
    } else {
        (frac | 1 << 52, ex - 1075)
    }
}

/// |x| rounded half up to `prec` fraction digits: (integer digits, fraction digits).
fn fixed(bits: u64, prec: u32) -> (Vec<u8>, Vec<u8>) {
    let (m, e) = parts(bits);
    let mut s = if m == 0 {
        vec![b'0']
    } else {
        scaled_dec(m, e, prec as i32)
    };
    if s.len() < prec as usize + 1 {
        let mut z = vec![b'0'; prec as usize + 1 - s.len()];
        z.extend_from_slice(&s);
        s = z;
    }
    let f = s.split_off(s.len() - prec as usize);
    (s, f)
}

/// Nonzero |x| rounded half up to `n` significant digits: (n digits, decimal exponent).
fn significant(bits: u64, n: u32) -> (Vec<u8>, i32) {
    let (m, e) = parts(bits);
    let bitlen = 64 - m.leading_zeros() as i32;
    let mut x10 = ((bitlen - 1 + e) as f64 * std::f64::consts::LOG10_2).floor() as i32;
    loop {
        let s = scaled_dec(m, e, n as i32 - 1 - x10);
        match s.len().cmp(&(n as usize)) {
            std::cmp::Ordering::Equal => return (s, x10),
            std::cmp::Ordering::Greater => {
                if s.len() == n as usize + 1 && s[0] == b'1' && s[1..].iter().all(|&c| c == b'0') {
                    // rounded up to 10^n: one more decade
                    return (s[..n as usize].to_vec(), x10 + 1);
                }
                x10 += 1;
            }
            std::cmp::Ordering::Less => x10 -= 1,
        }
    }
}

fn exponent(out: &mut Vec<u8>, e: i32, digits: usize, upper: bool) {
    out.push(if upper { b'E' } else { b'e' });
    out.push(if e < 0 { b'-' } else { b'+' });
    let s = e.unsigned_abs().to_string();
    for _ in s.len()..digits {
        out.push(b'0');
    }
    out.extend_from_slice(s.as_bytes());
}

/// Flags of one conversion (the C standard's `- + space # 0`).
#[derive(Clone, Copy, Default)]
pub struct Flags {
    pub minus: bool,
    pub plus: bool,
    pub space: bool,
    pub alt: bool,
    pub zero: bool,
}

/// Largest precision served (larger ones decline).
pub const MAX_PREC: u32 = 1100;

/// Format the double `bits` with conversion `t` (`f e E g G a A`) into `out`, padded to
/// `width`; `exp3`: three-digit exponents. None: left to the x86 code.
pub fn format(
    out: &mut Vec<u8>,
    bits: u64,
    t: u8,
    fl: Flags,
    width: u32,
    prec: Option<u32>,
    exp3: bool,
) -> Option<()> {
    if (bits >> 52) & 0x7ff == 0x7ff || prec.is_some_and(|p| p > MAX_PREC) {
        return None;
    }
    let neg = bits >> 63 != 0;
    let upper = t.is_ascii_uppercase();
    let nd = if exp3 { 3 } else { 2 };
    let mut mid = Vec::with_capacity(32);
    match t.to_ascii_lowercase() {
        b'a' => {
            if fl.minus {
                return None;
            }
            let mant = bits & ((1 << 52) - 1);
            let ex = ((bits >> 52) & 0x7ff) as i32;
            let mut lead = u32::from(ex != 0);
            let e2 = if ex != 0 {
                ex - 1023
            } else if mant != 0 {
                -1022
            } else {
                0
            };
            let hexd: Vec<u8> = match prec {
                None => format!("{mant:013x}").into_bytes(),
                Some(p) if p < 13 => {
                    let sh = 4 * (13 - p);
                    let mut m = mant >> sh;
                    if (mant & ((1u64 << sh) - 1)) * 2 >= 1u64 << sh {
                        m += 1;
                    }
                    if m >> (4 * p) != 0 {
                        lead += 1;
                        m &= (1u64 << (4 * p)) - 1;
                    }
                    if p == 0 {
                        Vec::new()
                    } else {
                        format!("{m:0w$x}", w = p as usize).into_bytes()
                    }
                }
                Some(p) => {
                    let mut v = format!("{mant:013x}").into_bytes();
                    v.resize(p as usize, b'0');
                    v
                }
            };
            mid.extend_from_slice(b"0x");
            mid.extend_from_slice(lead.to_string().as_bytes());
            if !hexd.is_empty() || fl.alt {
                mid.push(b'.');
            }
            mid.extend_from_slice(&hexd);
            mid.push(b'p');
            mid.push(if e2 < 0 { b'-' } else { b'+' });
            mid.extend_from_slice(e2.unsigned_abs().to_string().as_bytes());
            if upper {
                mid.make_ascii_uppercase();
            }
        }
        b'f' => {
            let p = prec.unwrap_or(6);
            let (ip, fp) = fixed(bits, p);
            mid.extend_from_slice(&ip);
            if p > 0 || fl.alt {
                mid.push(b'.');
            }
            mid.extend_from_slice(&fp);
        }
        b'e' => {
            let p = prec.unwrap_or(6);
            let (ds, e) = if bits << 1 == 0 {
                (vec![b'0'; p as usize + 1], 0)
            } else {
                significant(bits, p + 1)
            };
            mid.push(ds[0]);
            if p > 0 || fl.alt {
                mid.push(b'.');
            }
            mid.extend_from_slice(&ds[1..]);
            exponent(&mut mid, e, nd, upper);
        }
        b'g' => {
            let p = match prec.unwrap_or(6) {
                0 => 1,
                p => p,
            };
            let (ds, e) = if bits << 1 == 0 {
                (vec![b'0'; p as usize], 0)
            } else {
                significant(bits, p)
            };
            if (p as i32) > e && e >= -4 {
                let (ip, mut fp) = fixed(bits, (p as i32 - 1 - e) as u32);
                if !fl.alt {
                    while fp.last() == Some(&b'0') {
                        fp.pop();
                    }
                }
                mid.extend_from_slice(&ip);
                if !fp.is_empty() || fl.alt {
                    mid.push(b'.');
                }
                mid.extend_from_slice(&fp);
            } else {
                let mut frac = &ds[1..];
                if !fl.alt {
                    while let [rest @ .., b'0'] = frac {
                        frac = rest;
                    }
                }
                mid.push(ds[0]);
                if !frac.is_empty() || fl.alt {
                    mid.push(b'.');
                }
                mid.extend_from_slice(frac);
                exponent(&mut mid, e, nd, upper);
            }
        }
        _ => return None,
    }
    let sign: &[u8] = if neg {
        b"-"
    } else if fl.plus {
        b"+"
    } else if fl.space {
        b" "
    } else {
        b""
    };
    let fill = (width as usize).saturating_sub(sign.len() + mid.len());
    if fl.minus {
        out.extend_from_slice(sign);
        out.extend_from_slice(&mid);
        out.resize(out.len() + fill, b' ');
    } else if fl.zero {
        out.extend_from_slice(sign);
        let skip = if t.eq_ignore_ascii_case(&b'a') { 2 } else { 0 };
        out.extend_from_slice(&mid[..skip]);
        out.resize(out.len() + fill, b'0');
        out.extend_from_slice(&mid[skip..]);
    } else {
        out.resize(out.len() + fill, b' ');
        out.extend_from_slice(sign);
        out.extend_from_slice(&mid);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(spec: &str, x: f64, exp3: bool) -> Option<String> {
        // spec: flags width .prec type, no '%'
        let b = spec.as_bytes();
        let mut i = 0;
        let mut fl = Flags::default();
        while i < b.len() {
            match b[i] {
                b'-' => fl.minus = true,
                b'+' => fl.plus = true,
                b' ' => fl.space = true,
                b'#' => fl.alt = true,
                b'0' => fl.zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut width = 0;
        while b[i].is_ascii_digit() {
            width = width * 10 + (b[i] - b'0') as u32;
            i += 1;
        }
        let mut prec = None;
        if b[i] == b'.' {
            i += 1;
            let mut p = 0;
            while b[i].is_ascii_digit() {
                p = p * 10 + (b[i] - b'0') as u32;
                i += 1;
            }
            prec = Some(p);
        }
        let mut out = Vec::new();
        format(&mut out, x.to_bits(), b[i], fl, width, prec, exp3)?;
        Some(String::from_utf8(out).unwrap())
    }

    /// Lines of the engine's x86 output (bindings off), msvcrt.dll and ucrtbase.dll.
    #[test]
    fn matches_the_engine() {
        let t = |s, x, e3, want: &str| assert_eq!(f(s, x, e3).as_deref(), Some(want), "{s} {x}");
        t("f", 0.1, true, "0.100000");
        t("f", -0.0, true, "-0.000000");
        t(".0f", 0.5, true, "1");
        t(".0f", 2.5, true, "3");
        t(".0f", 1.5, true, "2");
        t(".30f", 0.1, true, "0.100000000000000005551115123126");
        t(".30f", 2.675, true, "2.674999999999999822364316059975");
        t(
            ".0f",
            1e300,
            true,
            "1000000000000000052504760255204420248704468581108159154915854115511802457988908195786371375080447864043704443832883878176942523235360430575644792184786706982848387200926575803737830233794788090059368953234970799945081119038967640880074652742780142494579258788820056842838115669472196386865459400540160",
        );
        t("e", 0.0, true, "0.000000e+000");
        t("e", 1.0, false, "1.000000e+00");
        t("e", 0.1, true, "1.000000e-001");
        t(".20g", 0.1, true, "0.10000000000000000555");
        t(".20g", 1e300, true, "1.0000000000000000525e+300");
        t(
            ".20g",
            f64::from_bits(1),
            true,
            "4.9406564584124654418e-324",
        );
        t("a", 0.1, true, "0x1.999999999999ap-4");
        t("a", f64::from_bits(1), true, "0x0.0000000000001p-1022");
        t(".0a", 1.5, true, "0x2p+0");
        t(".0a", 2.5, true, "0x1p+1");
        t(".3a", 1.7976931348623157e308, true, "0x2.000p+1023");
        t("g", 1e-5, true, "1e-005");
        t("g", 100000.0, true, "100000");
        t("g", 1e6, false, "1e+06");
        t("#g", 1.0, true, "1.00000");
        t("010.3f", -1.5, true, "-00001.500");
        t("+012.4e", 123.456, true, "+1.2346e+002");
        t("022a", 1.0, true, "0x001.0000000000000p+0");
        assert_eq!(f("f", f64::INFINITY, true), None);
        assert_eq!(f("f", f64::NAN, true), None);
        assert_eq!(f("-20a", 1.0, true), None);
    }

    /// A corpus of the engine's output (`[spec] <16 hex digits of the double> -> n [text]`
    /// lines, the lane tools' `fobs.exe r`): `VMMATE_FLOAT_CORPUS=<file>
    /// VMMATE_FLOAT_EXP3=0|1 cargo test -p vmmate-xtajit --lib corpus -- --ignored`.
    #[test]
    #[ignore]
    fn corpus() {
        let path = std::env::var("VMMATE_FLOAT_CORPUS").unwrap();
        let exp3 = std::env::var("VMMATE_FLOAT_EXP3").map_or(true, |v| v != "0");
        let (mut ok, mut declined) = (0, 0);
        for ln in std::fs::read_to_string(path).unwrap().lines() {
            let Some(rest) = ln.strip_prefix("[%") else {
                continue;
            };
            let (spec, rest) = rest.split_once("] ").unwrap();
            let (v, rest) = rest.split_once(" -> ").unwrap();
            if v.len() != 16 {
                continue;
            }
            let want = rest.split_once(" [").unwrap().1.strip_suffix(']').unwrap();
            let x = f64::from_bits(u64::from_str_radix(v, 16).unwrap());
            let spec = spec.replace(['l', 'L'], "");
            match f(&spec, x, exp3) {
                Some(s) => {
                    assert_eq!(s, want, "%{spec} {x:e} ({v})");
                    ok += 1;
                }
                None => declined += 1,
            }
        }
        println!("{ok} identical, {declined} declined");
        assert!(ok > 0);
    }

    /// The 128-bit path agrees with the big integers wherever it applies.
    #[test]
    fn u128_path() {
        let mut seed = 99u64;
        let mut hits = 0;
        for _ in 0..200_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let m = (seed >> 11) | 1;
            let e = (seed % 160) as i32 - 120;
            let p = ((seed >> 8) % 50) as i32 - 20;
            if let Some(v) = scaled_u128(m, e, p) {
                hits += 1;
                assert_eq!(
                    v.to_string().into_bytes(),
                    scaled(m, e, p).decimal(),
                    "{m} {e} {p}"
                );
            }
        }
        assert!(hits > 50_000, "{hits}");
    }

    #[test]
    fn big_arithmetic() {
        // 2^-1074 exactly has 751 significant digits; rounding at every length agrees with a
        // digit-by-digit reference
        let x: f64 = f64::from_bits(1);
        let (all, e) = significant(x.to_bits(), 760);
        assert_eq!(e, -324);
        assert_eq!(&all[751..], &[b'0'; 9]);
        for n in 1..60 {
            let (d, e2) = significant(x.to_bits(), n);
            let mut want = all[..n as usize].to_vec();
            if all[n as usize] >= b'5' {
                // half up on the exact digits
                let mut k = n as usize;
                while k > 0 {
                    k -= 1;
                    if want[k] == b'9' {
                        want[k] = b'0';
                    } else {
                        want[k] += 1;
                        break;
                    }
                }
            }
            assert_eq!((d, e2), (want, e), "{n}");
        }
    }
}
