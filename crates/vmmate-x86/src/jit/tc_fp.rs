//! Emitter fingerprint hashing shared by `build.rs` (compile time) and unit tests.
//! Pure Rust, zero external dependencies.

/// Pure-Rust SHA-256 (FIPS 180-4).
pub(crate) struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self {
            h: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub(crate) fn update_lp(&mut self, data: &[u8]) {
        self.update(&(data.len() as u64).to_le_bytes());
        self.update(data);
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in self.h.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    pub(crate) fn finish(mut self) -> [u8; 32] {
        let bits = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        let pad = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let zeros = [0u8; 64];
        let mut left = pad;
        while left > 0 {
            let n = left.min(64);
            self.update(&zeros[..n]);
            left -= n;
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, word) in self.h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Normalize `CARGO_ENCODED_RUSTFLAGS` (0x1f-separated) to deterministic flag tokens: keeps every
/// flag verbatim (including `-C`/`--codegen` and `-Z` values), dropping values only for
/// path-bearing flags (`profile-use`, `profile-generate`, `remap-path-prefix`, `-L`, `-o`,
/// `--out-dir`, `--extern`, `linker`, `link-arg(s)`, `incremental`, and any `--emit` with a path).
pub(crate) fn normalize_rustflags(encoded: &str) -> Vec<String> {
    let raw: Vec<&str> = encoded.split('\x1f').filter(|s| !s.is_empty()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let tok = raw[i];
        i += 1;
        if tok == "-C" || tok == "--codegen" {
            if let Some(&arg) = raw.get(i) {
                i += 1;
                out.push(norm_c_flag(arg));
            } else {
                out.push("-C".into());
            }
            continue;
        }
        if let Some(arg) = tok.strip_prefix("--codegen=") {
            out.push(norm_c_flag(arg));
            continue;
        }
        if let Some(arg) = tok.strip_prefix("-C") {
            out.push(norm_c_flag(arg));
            continue;
        }
        if tok == "-Z" {
            if let Some(&arg) = raw.get(i) {
                i += 1;
                out.push(format!("-Z{arg}"));
            } else {
                out.push("-Z".into());
            }
            continue;
        }
        if tok == "--cfg" {
            if let Some(&arg) = raw.get(i) {
                i += 1;
                out.push(format!("--cfg={arg}"));
            } else {
                out.push("--cfg".into());
            }
            continue;
        }
        if tok == "--remap-path-prefix" {
            if raw.get(i).is_some() {
                i += 1;
            }
            out.push("--remap-path-prefix".into());
            continue;
        }
        if tok.starts_with("--remap-path-prefix=") {
            out.push("--remap-path-prefix".into());
            continue;
        }
        if matches!(tok, "-L" | "-o" | "--out-dir" | "--extern") {
            if raw.get(i).is_some() {
                i += 1;
            }
            out.push(tok.to_string());
            continue;
        }
        if tok.starts_with("-L") {
            out.push("-L".into());
            continue;
        }
        if tok.starts_with("-o") {
            out.push("-o".into());
            continue;
        }
        if tok.starts_with("--out-dir=") {
            out.push("--out-dir".into());
            continue;
        }
        if tok.starts_with("--extern=") {
            out.push("--extern".into());
            continue;
        }
        if tok == "--emit" {
            if let Some(&arg) = raw.get(i) {
                i += 1;
                out.push(norm_emit_flag(arg));
            } else {
                out.push("--emit".into());
            }
            continue;
        }
        if let Some(arg) = tok.strip_prefix("--emit=") {
            out.push(norm_emit_flag(arg));
            continue;
        }
        // Keep every other flag verbatim (including values).
        out.push(tok.to_string());
    }
    out
}

fn norm_c_flag(arg: &str) -> String {
    let k = arg.split_once('=').map_or(arg, |(k, _)| k);
    let k_norm = k.replace('_', "-");
    match k_norm.as_str() {
        "profile-use" | "profile-generate" | "remap-path-prefix" | "linker" | "link-arg"
        | "link-args" | "incremental" => format!("-C{k_norm}"),
        _ => format!("-C{arg}"),
    }
}

fn norm_emit_flag(arg: &str) -> String {
    let parts: Vec<&str> = arg
        .split(',')
        .map(|item| item.split_once('=').map_or(item, |(kind, _)| kind))
        .collect();
    format!("--emit={}", parts.join(","))
}

/// Extract relative `path = "..."` dependency entries from `[dependencies]`,
/// `[build-dependencies]`, `[target.*.dependencies]`, and `[target.*.build-dependencies]`
/// (including dotted sub-tables) in a `Cargo.toml`. Fails closed by panicking on any
/// `workspace = true` dependency in those tables.
pub(crate) fn parse_cargo_path_deps(toml: &str) -> Vec<String> {
    try_parse_cargo_path_deps(toml).unwrap_or_else(|e| panic!("{e}"))
}

pub(crate) fn try_parse_cargo_path_deps(toml: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut in_deps = false;
    for raw_line in toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") {
            in_deps = false;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let hdr = line[1..line.len() - 1].trim();
            in_deps = is_dep_table_header(hdr);
            continue;
        }
        if !in_deps {
            continue;
        }
        if has_workspace_true(line) {
            return Err(format!(
                "dependency `{line}` uses `workspace = true`, which build.rs cannot trace into the path-dependency closure; resolve it or update FP_CRATES in crates/vmmate-x86/build.rs"
            ));
        }
        extract_path_values(line, &mut out);
    }
    Ok(out)
}

fn is_dep_table_header(hdr: &str) -> bool {
    hdr == "dependencies"
        || hdr.starts_with("dependencies.")
        || hdr == "build-dependencies"
        || hdr.starts_with("build-dependencies.")
        || (hdr.starts_with("target.")
            && (hdr.ends_with(".dependencies")
                || hdr.contains(".dependencies.")
                || hdr.ends_with(".build-dependencies")
                || hdr.contains(".build-dependencies.")))
}

fn has_workspace_true(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < bytes.len() {
                if q == b'"' && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        let boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'{' | b',' | b'(' | b'[' | b'.'
            );
        if boundary && line[i..].starts_with("workspace") {
            let mut j = i + "workspace".len();
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if line[j..].starts_with("true") {
                    let end = j + "true".len();
                    if end == bytes.len()
                        || matches!(bytes[end], b' ' | b'\t' | b',' | b'}' | b']' | b')')
                    {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    quote = None;
                }
            }
            Some(_) => unreachable!(),
            None => {
                if b == b'#' {
                    return &line[..i];
                }
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                }
            }
        }
        i += 1;
    }
    line
}

fn extract_path_values(line: &str, out: &mut Vec<String>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let q = b;
            i += 1;
            while i < bytes.len() {
                if q == b'"' && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        let boundary = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'{' | b',' | b'(' | b'[' | b'.'
            );
        if boundary && line[i..].starts_with("path") {
            let mut j = i + 4;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let q = bytes[j];
                    j += 1;
                    let start = j;
                    while j < bytes.len() && bytes[j] != q {
                        if q == b'"' && bytes[j] == b'\\' {
                            j += 2;
                            continue;
                        }
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == q {
                        out.push(line[start..j].to_string());
                        i = j + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
}

/// Build-environment inputs hashed alongside source files into `VMMATE_X86_EMITTER_FP`.
pub(crate) struct BuildEnv<'a> {
    pub(crate) rustc_vv: &'a str,
    pub(crate) opt_level: &'a str,
    pub(crate) profile: &'a str,
    pub(crate) debug: &'a str,
    pub(crate) target: &'a str,
    pub(crate) encoded_rustflags: &'a str,
    pub(crate) cfgs: &'a [(&'a str, &'a str)],
    pub(crate) features: &'a [(&'a str, &'a str)],
}

/// Hash `(files, env)` into a 32-lowercase-hex-digit (128-bit) fingerprint.
pub(crate) fn compute_hex32(files: &[(&str, &[u8])], env: &BuildEnv<'_>) -> String {
    let mut h = Sha256::new();
    h.update(b"vmm-x86-emitter-fp-v1\0");
    h.update(&(files.len() as u64).to_le_bytes());
    for &(rel, bytes) in files {
        h.update_lp(rel.as_bytes());
        h.update_lp(bytes);
    }
    h.update(b"env\0");
    for field in [
        env.rustc_vv,
        env.opt_level,
        env.profile,
        env.debug,
        env.target,
    ] {
        h.update_lp(field.as_bytes());
    }
    let mut cfgs: Vec<(&str, &str)> = env.cfgs.to_vec();
    cfgs.sort_unstable();
    h.update(&(cfgs.len() as u64).to_le_bytes());
    for (k, v) in cfgs {
        h.update_lp(k.as_bytes());
        h.update_lp(v.as_bytes());
    }
    let mut feats: Vec<(&str, &str)> = env.features.to_vec();
    feats.sort_unstable();
    h.update(&(feats.len() as u64).to_le_bytes());
    for (k, v) in feats {
        h.update_lp(k.as_bytes());
        h.update_lp(v.as_bytes());
    }
    let flags = normalize_rustflags(env.encoded_rustflags);
    h.update(&(flags.len() as u64).to_le_bytes());
    for f in flags {
        h.update_lp(f.as_bytes());
    }
    let digest = h.finish();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_env<'a>() -> BuildEnv<'a> {
        BuildEnv {
            rustc_vv: "rustc 1.99.0",
            opt_level: "3",
            profile: "release",
            debug: "false",
            target: "aarch64-apple-darwin",
            encoded_rustflags: "",
            cfgs: &[
                ("CARGO_CFG_PANIC", "abort"),
                ("CARGO_CFG_TARGET_ARCH", "aarch64"),
                ("CARGO_CFG_TARGET_FEATURE", "lse,neon"),
                ("CARGO_CFG_TARGET_OS", "macos"),
                ("CARGO_CFG_TARGET_VENDOR", "apple"),
            ],
            features: &[],
        }
    }

    #[test]
    fn codegen_and_cfg_flags_affect_fingerprint() {
        let files: &[(&str, &[u8])] = &[("crates/vmmate-x86/src/lib.rs", b"pub fn x() {}")];
        let base = base_env();
        let fp_base = compute_hex32(files, &base);

        // opt-level=2 vs 3 via -C and --codegen (both '=' and separate-argument forms).
        let opt2_c = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-Copt-level=2",
                ..base
            },
        );
        let opt2_c_sep = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-C\x1fopt-level=2",
                ..base
            },
        );
        let opt2_cg_eq = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--codegen=opt-level=2",
                ..base
            },
        );
        let opt2_cg_sep = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--codegen\x1fopt-level=2",
                ..base
            },
        );
        let opt3_cg_eq = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--codegen=opt-level=3",
                ..base
            },
        );
        assert_eq!(opt2_c, opt2_c_sep);
        assert_eq!(opt2_c, opt2_cg_eq);
        assert_eq!(opt2_c, opt2_cg_sep);
        assert_ne!(opt2_cg_eq, opt3_cg_eq, "opt-level=2 vs 3 must differ");

        // target-cpu change changes the fingerprint.
        let cpu1 = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-Ctarget-cpu=apple-m1",
                ..base
            },
        );
        let cpu2 = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--codegen=target-cpu=apple-m2",
                ..base
            },
        );
        assert_ne!(cpu1, cpu2, "target-cpu must change fingerprint");
        assert_ne!(fp_base, cpu1);

        // panic change (via flag and via CARGO_CFG_PANIC) changes the fingerprint.
        let panic_unwind_flag = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-Cpanic=unwind",
                ..base
            },
        );
        let panic_abort_flag = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--codegen\x1fpanic=abort",
                ..base
            },
        );
        assert_ne!(
            panic_unwind_flag, panic_abort_flag,
            "panic flag must change fingerprint"
        );
        let panic_unwind_cfg = compute_hex32(
            files,
            &BuildEnv {
                cfgs: &[
                    ("CARGO_CFG_PANIC", "unwind"),
                    ("CARGO_CFG_TARGET_ARCH", "aarch64"),
                    ("CARGO_CFG_TARGET_FEATURE", "lse,neon"),
                    ("CARGO_CFG_TARGET_OS", "macos"),
                    ("CARGO_CFG_TARGET_VENDOR", "apple"),
                ],
                ..base
            },
        );
        assert_ne!(
            fp_base, panic_unwind_cfg,
            "CARGO_CFG_PANIC change must change fingerprint"
        );

        // -Z flag value changes the fingerprint; separate and attached forms match.
        let z_asan = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-Zsanitizer=address",
                ..base
            },
        );
        let z_asan_sep = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-Z\x1fsanitizer=address",
                ..base
            },
        );
        let z_tsan = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-Zsanitizer=thread",
                ..base
            },
        );
        assert_eq!(z_asan, z_asan_sep);
        assert_ne!(z_asan, z_tsan, "-Z flag value must change fingerprint");

        // --cfg and CARGO_CFG_* each change the fingerprint.
        let cfg1 = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--cfg=custom_a",
                ..base
            },
        );
        let cfg2 = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--cfg\x1fcustom_b",
                ..base
            },
        );
        assert_ne!(fp_base, cfg1);
        assert_ne!(cfg1, cfg2, "--cfg must change fingerprint");
        let cfg_env = compute_hex32(
            files,
            &BuildEnv {
                cfgs: &[
                    ("CARGO_CFG_CUSTOM_A", ""),
                    ("CARGO_CFG_PANIC", "abort"),
                    ("CARGO_CFG_TARGET_ARCH", "aarch64"),
                    ("CARGO_CFG_TARGET_FEATURE", "lse,neon"),
                    ("CARGO_CFG_TARGET_OS", "macos"),
                    ("CARGO_CFG_TARGET_VENDOR", "apple"),
                ],
                ..base
            },
        );
        assert_ne!(fp_base, cfg_env, "CARGO_CFG_* must change fingerprint");

        // Non-path -C flags like llvm-args and overflow-checks keep their values verbatim.
        assert_ne!(
            compute_hex32(
                files,
                &BuildEnv {
                    encoded_rustflags: "-Coverflow-checks=on",
                    ..base
                },
            ),
            compute_hex32(
                files,
                &BuildEnv {
                    encoded_rustflags: "-Coverflow-checks=off",
                    ..base
                },
            ),
        );
    }

    #[test]
    fn path_bearing_flags_drop_paths_only() {
        let files: &[(&str, &[u8])] = &[("crates/vmmate-x86/src/lib.rs", b"pub fn x() {}")];
        let base = base_env();

        // profile-use path change does NOT change the fingerprint (both -C and --codegen forms).
        let pgo1 = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "-Cprofile-use=/tmp/a/p.profdata",
                ..base
            },
        );
        let pgo2 = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--codegen=profile-use=/var/b/q.profdata",
                ..base
            },
        );
        let pgo3 = compute_hex32(
            files,
            &BuildEnv {
                encoded_rustflags: "--codegen\x1fprofile-use=/opt/c/r.profdata",
                ..base
            },
        );
        assert_eq!(pgo1, pgo2);
        assert_eq!(pgo1, pgo3);
        assert_ne!(
            pgo1,
            compute_hex32(files, &base),
            "profile-use on vs off must still differ"
        );

        // Other path-bearing flags also ignore path changes while keeping flag presence.
        let paths_a = "-Cprofile-generate=/a\x1f--remap-path-prefix=/a=/b\x1f-L\x1f/a\x1f-o\x1f/a/out\x1f--out-dir=/a\x1f--extern=foo=/a/libfoo.rlib\x1f-Clinker=/a/ld\x1f-Clink-arg=-Wl,/a\x1f-Clink-args=-L/a\x1f-Cincremental=/a/inc\x1f--emit=link=/a/x,dep-info=/a/x.d";
        let paths_b = "--codegen=profile-generate=/z\x1f--remap-path-prefix\x1f/z=/y\x1f-L/z\x1f-o/z/out\x1f--out-dir\x1f/z\x1f--extern\x1ffoo=/z/libfoo.rlib\x1f--codegen\x1flinker=/z/ld\x1f--codegen=link-arg=-Wl,/z\x1f--codegen=link-args=-L/z\x1f--codegen=incremental=/z/inc\x1f--emit\x1flink=/z/y,dep-info=/z/y.d";
        assert_eq!(
            compute_hex32(
                files,
                &BuildEnv {
                    encoded_rustflags: paths_a,
                    ..base
                },
            ),
            compute_hex32(
                files,
                &BuildEnv {
                    encoded_rustflags: paths_b,
                    ..base
                },
            ),
        );

        // --emit kinds still matter when non-path kinds differ.
        assert_ne!(
            compute_hex32(
                files,
                &BuildEnv {
                    encoded_rustflags: "--emit=link=/a/x",
                    ..base
                },
            ),
            compute_hex32(
                files,
                &BuildEnv {
                    encoded_rustflags: "--emit=asm=/a/x",
                    ..base
                },
            ),
        );
    }

    #[test]
    fn parse_cargo_path_deps_reads_normal_target_and_build_deps() {
        let toml = r#"
[package]
name = "example"
edition.workspace = true

[dependencies]
libc = "=0.2.177"
foo = { path = "../foo" }
# bar = { path = "../commented" }
# ws_comment = { workspace = true }
baz = { version = "0.1", path = '../baz', features = ["a"] }
not_a_path = { foo_path = "../ignored" }
not_ws = { my_workspace = true, package = "workspace = true" }

[dependencies.sub]
path = "../sub"

[target.'cfg(not(target_os = "macos"))'.dependencies]
qux = { path = "../qux" }

[dev-dependencies]
devonly = { path = "../devonly" }
devws = { workspace = true }

[build-dependencies]
buildonly = { path = "../buildonly" }

[target.'cfg(unix)'.build-dependencies]
target_build = { path = "../target-build" }

[lints]
workspace = true
"#;
        let deps = parse_cargo_path_deps(toml);
        assert_eq!(
            deps,
            vec![
                "../foo",
                "../baz",
                "../sub",
                "../qux",
                "../buildonly",
                "../target-build"
            ]
        );
    }

    #[test]
    fn parse_cargo_path_deps_rejects_workspace_deps_fail_closed() {
        for toml in [
            "[dependencies]\nfoo = { workspace = true }\n",
            "[target.'cfg(unix)'.dependencies]\nfoo = { workspace = true, features = [\"a\"] }\n",
            "[build-dependencies]\nfoo.workspace = true\n",
            "[target.'cfg(unix)'.build-dependencies]\nfoo = { workspace = true }\n",
            "[dependencies.foo]\nworkspace = true\n",
            "[build-dependencies.foo]\nworkspace = true\n",
        ] {
            let err = try_parse_cargo_path_deps(toml)
                .expect_err(&format!("expected fail-closed error for:\n{toml}"));
            assert!(
                err.contains("update FP_CRATES"),
                "expected 'update FP_CRATES' in error {err:?} for:\n{toml}"
            );
        }
    }
}
