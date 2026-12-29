//! Golden data: Rosetta's results recorded once, so the oracle tests run without Rosetta
//! (Rosetta is only a temporary oracle).
//!
//! Each oracle test opens a [`GoldenOracle`] by name instead of an [`Oracle`]. Every case's
//! result is one line of `tests/golden/<name>.txt`: `<key> <result> [x86-<tag>]`.
//! - The key ([`golden_key`]) hashes the case's code, input data and input state, so a changed
//!   generator or snippet is reported as a missing case, never compared against stale data.
//! - The result ([`golden_encode`]) is stored as the changes from the input (RFLAGS and MXCSR
//!   always, changed GPRs, XMM registers and 8-byte data words), or `S<signal>` for a fault.
//!   Pointers into the test window are stored relative to its usual address.
//! - A line tagged `x86-...` holds x86's result where Rosetta deviates (tests/deviations.rs).
//!
//! `VMMATE_X86_GOLDEN=record` runs Rosetta and writes the file when the test passes;
//! `check` uses the file only; unset uses Rosetta when present and the file otherwise.

use super::{Oracle, Snap, window};

/// Where the test window usually lands; window pointers are stored relative to it.
const GOLDEN_BASE: u64 = super::WINDOW_BASE;
const GOLDEN_SPAN: u64 = 0x30_0000;

fn norm(v: u64) -> u64 {
    let base = window().code;
    if (base..base + GOLDEN_SPAN).contains(&v) {
        v - base + GOLDEN_BASE
    } else {
        v
    }
}

fn denorm(v: u64) -> u64 {
    if (GOLDEN_BASE..GOLDEN_BASE + GOLDEN_SPAN).contains(&v) {
        v - GOLDEN_BASE + window().code
    } else {
        v
    }
}

fn data_word(d: &[u8], k: usize) -> u64 {
    let mut b = [0u8; 8];
    let end = (k + 8).min(d.len());
    b[..end - k].copy_from_slice(&d[k..end]);
    u64::from_le_bytes(b)
}

/// The key of one oracle case: FNV-1a over the code, the input data and the input state
/// (window pointers made relative, so the key does not depend on where the window landed).
pub fn golden_key(code: &[u8], data: &[u8], s: &Snap) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut put = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    for &b in code {
        put(b);
    }
    put(0xff);
    for &b in data {
        put(b);
    }
    let mut n = *s;
    for g in n.gpr.iter_mut() {
        *g = norm(*g);
    }
    for b in n.to_bytes() {
        put(b);
    }
    h
}

/// Encode an oracle result as its changes from the input (see the module comment).
pub fn golden_encode(input: &Snap, data: &[u8], res: &Result<(Snap, Vec<u8>), i32>) -> String {
    let (s, out) = match res {
        Err(sig) => return format!("S{sig}"),
        Ok(r) => r,
    };
    let mut t = format!("f={:x} m={:x}", s.rflags, s.mxcsr);
    for r in 0..16 {
        if s.gpr[r] != input.gpr[r] {
            t += &format!(" r{r}={:x}", norm(s.gpr[r]));
        }
    }
    for r in 0..16 {
        if s.xmm[r] != input.xmm[r] {
            t += &format!(" x{r}={:x}:{:x}", s.xmm[r][0], s.xmm[r][1]);
        }
    }
    for k in (0..data.len()).step_by(8) {
        let (a, b) = (data_word(data, k), data_word(out, k));
        if a != b {
            t += &format!(" d{k:x}={:x}", norm(b));
        }
    }
    t
}

/// Decode [`golden_encode`]'s text against the case's input (None: malformed).
pub fn golden_decode(
    input: &Snap,
    data: &[u8],
    text: &str,
) -> Option<Result<(Snap, Vec<u8>), i32>> {
    let mut s = *input;
    let mut out = data.to_vec();
    let hex = |x: &str| u64::from_str_radix(x, 16).ok();
    for f in text.split_whitespace() {
        if f.starts_with("x86-") {
            break;
        }
        if let Some(sig) = f.strip_prefix('S') {
            return sig.parse().ok().map(Err);
        }
        let (k, v) = f.split_once('=')?;
        let idx = || k[1..].parse::<usize>().ok().filter(|&n| n < 16);
        match k.as_bytes().first()? {
            b'f' => s.rflags = hex(v)?,
            b'm' => s.mxcsr = hex(v)?,
            b'r' => s.gpr[idx()?] = denorm(hex(v)?),
            b'x' => {
                let (lo, hi) = v.split_once(':')?;
                s.xmm[idx()?] = [hex(lo)?, hex(hi)?];
            }
            b'd' => {
                let off = usize::from_str_radix(&k[1..], 16).ok()?;
                if off >= out.len() {
                    return None;
                }
                let w = denorm(hex(v)?).to_le_bytes();
                let end = (off + 8).min(out.len());
                out[off..end].copy_from_slice(&w[..end - off]);
            }
            _ => return None,
        }
    }
    Some(Ok((s, out)))
}

/// Where a [`GoldenOracle`]'s results come from (`VMMATE_X86_GOLDEN`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoldenMode {
    /// Rosetta, nothing written (the default when Rosetta runs).
    Live,
    /// Rosetta, written to the golden file when the test passes (`record`).
    Record,
    /// The golden file only (`check`, or the default without Rosetta).
    Check,
}

/// An oracle backed by golden data (see the module comment).
pub struct GoldenOracle {
    name: String,
    mode: GoldenMode,
    live: Option<Oracle>,
    table: std::collections::HashMap<u64, String>,
    lines: Vec<String>,
    seen: std::collections::HashSet<u64>,
    checked: usize,
}

impl GoldenOracle {
    /// Path of golden set `name`.
    pub fn path(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(format!("{name}.txt"))
    }

    /// Open golden set `name`; None (after a SKIP line) when neither Rosetta nor the data is
    /// available.
    pub fn start(name: &str) -> Option<GoldenOracle> {
        if window().code != GOLDEN_BASE {
            eprintln!(
                "{name}: the test window is at {:#x}, not {GOLDEN_BASE:#x}: golden values that hold parts of window addresses will not match",
                window().code
            );
        }
        let env = std::env::var("VMMATE_X86_GOLDEN").unwrap_or_default();
        let live = if env == "check" {
            None
        } else {
            Oracle::start()
        };
        let mode = match (env.as_str(), live.is_some()) {
            ("record", true) => GoldenMode::Record,
            ("record", false) => {
                eprintln!("SKIP {name}: VMMATE_X86_GOLDEN=record needs Rosetta");
                return None;
            }
            (_, true) => GoldenMode::Live,
            (_, false) => GoldenMode::Check,
        };
        let mut table = std::collections::HashMap::new();
        if mode == GoldenMode::Check {
            let Ok(text) = std::fs::read_to_string(Self::path(name)) else {
                eprintln!(
                    "SKIP {name}: x86 oracle not available (needs Rosetta and the x86_64-apple-darwin target) and no golden data"
                );
                return None;
            };
            for l in text.lines() {
                if let Some((k, rest)) = l.split_once(' ')
                    && let Ok(k) = u64::from_str_radix(k, 16)
                {
                    table.insert(k, rest.to_string());
                }
            }
        }
        Some(GoldenOracle {
            name: name.to_string(),
            mode,
            live,
            table,
            lines: Vec::new(),
            seen: Default::default(),
            checked: 0,
        })
    }

    pub fn mode(&self) -> GoldenMode {
        self.mode
    }

    fn stored(&mut self, key: u64, what: &str) -> &str {
        self.checked += 1;
        match self.table.get(&key) {
            Some(t) => t,
            None => panic!(
                "{}: {what} {key:016x} is not in the golden data (inputs changed? re-record with VMMATE_X86_GOLDEN=record)",
                self.name
            ),
        }
    }

    /// Like [`Oracle::run`], from Rosetta or from the golden data. A case missing from the
    /// golden data panics.
    pub fn run(&mut self, code: &[u8], data: &[u8], s: &Snap) -> Result<(Snap, Vec<u8>), i32> {
        let key = golden_key(code, data, s);
        if self.mode == GoldenMode::Check {
            let name = self.name.clone();
            let text = self.stored(key, "case").to_string();
            return golden_decode(s, data, &text)
                .unwrap_or_else(|| panic!("{name}: bad golden line {key:016x} {text}"));
        }
        let r = self.live.as_mut().expect("oracle").run(code, data, s);
        self.note(key, golden_encode(s, data, &r));
        r
    }

    /// x86's result for a case where Rosetta deviates (`tag` names the deviation): from the
    /// golden data in check mode, else `x86` computes it with the live oracle (e.g. by running
    /// an equivalent sequence of instructions Rosetta gets right) and it is recorded tagged.
    pub fn x86(
        &mut self,
        tag: &str,
        code: &[u8],
        data: &[u8],
        s: &Snap,
        x86: impl FnOnce(&mut Oracle) -> Result<(Snap, Vec<u8>), i32>,
    ) -> Result<(Snap, Vec<u8>), i32> {
        let key = golden_key(code, data, s);
        if self.mode == GoldenMode::Check {
            let name = self.name.clone();
            let text = self.stored(key, tag).to_string();
            return golden_decode(s, data, &text)
                .unwrap_or_else(|| panic!("{name}: bad golden line {key:016x} {text}"));
        }
        let r = x86(self.live.as_mut().expect("oracle"));
        self.note(key, format!("{} x86-{tag}", golden_encode(s, data, &r)));
        r
    }

    /// The live Rosetta oracle (None in check mode).
    pub fn rosetta(&mut self) -> Option<&mut Oracle> {
        self.live.as_mut()
    }

    fn note(&mut self, key: u64, text: String) {
        if self.mode == GoldenMode::Record && self.seen.insert(key) {
            self.lines.push(format!("{key:016x} {text}"));
        }
    }
}

impl Drop for GoldenOracle {
    fn drop(&mut self) {
        match self.mode {
            GoldenMode::Record if !std::thread::panicking() => {
                let p = Self::path(&self.name);
                if let Some(d) = p.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                std::fs::write(&p, self.lines.join("\n") + "\n").expect("write golden data");
                eprintln!("recorded {} ({} cases)", p.display(), self.lines.len());
            }
            GoldenMode::Check => eprintln!(
                "{}: {} cases from golden data (no Rosetta)",
                self.name, self.checked
            ),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let w = window();
        let mut a = Snap::default();
        a.gpr[3] = w.data;
        a.mxcsr = 0x1f80;
        let data: Vec<u8> = (0..44u8).collect();
        let mut b = a;
        b.gpr[0] = 7;
        b.gpr[4] = w.data + 0x40;
        b.rflags = 0x246;
        b.xmm[5] = [1, 2];
        let mut out = data.clone();
        out[3] = 0xaa;
        out[40..44].copy_from_slice(&[9, 9, 9, 9]);
        let res = Ok((b, out));
        let t = golden_encode(&a, &data, &res);
        assert_eq!(golden_decode(&a, &data, &t), Some(res.clone()));
        assert_eq!(golden_decode(&a, &data, &format!("{t} x86-tag")), Some(res));
        assert_eq!(golden_decode(&a, &data, "S11"), Some(Err(11)));
        assert_eq!(golden_decode(&a, &data, "r16=1"), None);
    }
}
