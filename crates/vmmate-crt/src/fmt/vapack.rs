// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Test-only: printf arguments given as 8-byte slots, laid out as an i386 or 64-bit Windows
//! `va_list`. Shared by the unit tests (`fmt::va`) and the Wine oracle
//! (tests/oracle/mod.rs includes this file by path), which packs for the oracle's arch.

/// The `va_list` bytes of `a` for printf format `f`: with `slot32` (i386) each `int`, `unsigned`
/// and pointer argument takes 4 bytes and each `__int64` and `double` 8; else every slot is 8.
pub fn pack(f: &[u8], a: &[u64], slot32: bool) -> Vec<u8> {
    let wide = kinds(f);
    let mut bytes = Vec::new();
    for (i, &v) in a.iter().enumerate() {
        if !slot32 || wide.get(i).copied().unwrap_or(false) {
            bytes.extend_from_slice(&v.to_le_bytes());
        } else {
            bytes.extend_from_slice(&(v as u32).to_le_bytes());
        }
    }
    bytes
}

/// Per argument of printf format `f`: true for an 8-byte slot (i386).
pub fn kinds(f: &[u8]) -> Vec<bool> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < f.len() {
        if f[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        if f.get(i) == Some(&b'%') {
            i += 1;
            continue;
        }
        let mut long = false;
        while i < f.len() {
            let c = f[i];
            match c {
                b'*' => out.push(false),
                b'-'
                | b'+'
                | b' '
                | b'#'
                | b'0'..=b'9'
                | b'.'
                | b'h'
                | b'l'
                | b'L'
                | b'w'
                | b'N'
                | b'T' => {
                    if c == b'l' && f.get(i + 1) == Some(&b'l') {
                        long = true;
                        i += 1;
                    }
                }
                b'I' => {
                    if f[i + 1..].starts_with(b"64") {
                        long = true;
                        i += 2;
                    } else if f[i + 1..].starts_with(b"32") {
                        i += 2;
                    }
                }
                b'j' => long = true,
                b'z' | b't' => {}
                b'a' | b'A' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G' => {
                    out.push(true);
                    break;
                }
                b'd' | b'i' | b'o' | b'u' | b'x' | b'X' => {
                    out.push(long);
                    break;
                }
                _ => {
                    out.push(false);
                    break;
                }
            }
            i += 1;
        }
        i += 1;
    }
    out
}
