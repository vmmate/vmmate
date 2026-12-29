//! Decoder coverage of real code: reads `llvm-objdump -d` output of an x86-64 PE on stdin and
//! reports the instructions `decode::decode` rejects, grouped by mnemonic (most frequent first).
//!
//! `llvm-objdump -d --no-show-raw-insn=false prog.exe | cargo run -p vmmate-x86 --example decode_sweep`
//!
//! `VMMATE_SWEEP_32=1`: an i386 PE (32-bit decoder). Instructions decoded with a different
//! length than llvm-objdump's are reported as `LEN <mnemonic>`.

use std::collections::HashMap;
use std::io::BufRead;

use vmmate_x86::decode;

fn main() {
    let mut total = 0u64;
    let mut bad: HashMap<String, (u64, String)> = HashMap::new();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        // "   140001000: 48 83 ec 28                   subq    $0x28, %rsp"
        let Some((addr, rest)) = line.trim_start().split_once(':') else {
            continue;
        };
        let Ok(addr) = u64::from_str_radix(addr.trim(), 16) else {
            continue;
        };
        let mut bytes = Vec::new();
        let mut text = String::new();
        for (k, tok) in rest.split('\t').enumerate() {
            if k == 0 {
                for b in tok.split_whitespace() {
                    if let Ok(v) = u8::from_str_radix(b, 16) {
                        bytes.push(v);
                    }
                }
            } else {
                text.push_str(tok.trim());
                text.push(' ');
            }
        }
        if bytes.is_empty() || text.starts_with("<unknown>") {
            continue;
        }
        total += 1;
        let mut buf = bytes.clone();
        buf.resize(decode::MAX_LEN, 0x90);
        let m32 = std::env::var_os("VMMATE_SWEEP_32").is_some();
        let r = decode::decode_mode(&buf, addr, m32);
        let len_bad = matches!(r, Ok(ref i) if i.len as usize != bytes.len());
        if r.is_err() || len_bad {
            let mut mnem = text.split_whitespace().next().unwrap_or("?").to_string();
            if len_bad {
                mnem = format!("LEN {mnem}");
            }
            let e = bad.entry(mnem).or_insert((0, String::new()));
            e.0 += 1;
            if e.1.is_empty() {
                e.1 = format!("{addr:#x}: {} {}", hex(&bytes), text.trim());
            }
        }
    }
    let mut v: Vec<_> = bad.into_iter().collect();
    v.sort_by_key(|(_, (n, _))| std::cmp::Reverse(*n));
    let nbad: u64 = v.iter().map(|(_, (n, _))| n).sum();
    println!("{total} instructions, {nbad} not decoded");
    for (m, (n, ex)) in v {
        println!("{n:8} {m:12} e.g. {ex}");
    }
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}
