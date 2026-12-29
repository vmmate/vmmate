//! Test-only helpers for the SM1-3 translator tests: a small D3D9 shader assembler
//! (Microsoft asm syntax: `ps_2_0; dcl t0; texld r0, t0, s0; mov oC0, r0`) and, on
//! macOS, a harness that translates a VS/PS pair and draws it with the pixel-test rig.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

#[cfg(target_os = "macos")]
pub mod draw;

/// Assemble D3D9 shader assembly (instructions separated by newlines or `;`, `//`
/// comments). Panics on syntax errors (test input).
pub fn asm(src: &str) -> Vec<u32> {
    let mut lines = src
        .split(['\n', ';'])
        .map(|l| l.split("//").next().unwrap().trim())
        .filter(|l| !l.is_empty());
    let ver = lines.next().expect("version line");
    let (vertex, major, minor) = version(ver);
    let mut a = A {
        vertex,
        major,
        out: vec![
            (if vertex { 0xfffe_0000 } else { 0xffff_0000 }) | (major as u32) << 8 | minor as u32,
        ],
    };
    for l in lines {
        a.line(l);
    }
    a.out.push(0x0000_ffff);
    a.out
}

fn version(v: &str) -> (bool, u8, u8) {
    let p: Vec<&str> = v.split('_').collect();
    assert_eq!(p.len(), 3, "version {v}");
    let vertex = match p[0] {
        "vs" => true,
        "ps" => false,
        _ => panic!("version {v}"),
    };
    let major = p[1].parse().unwrap();
    let minor = if p[2] == "x" {
        1
    } else {
        p[2].parse().unwrap()
    };
    (vertex, major, minor)
}

struct A {
    vertex: bool,
    major: u8,
    out: Vec<u32>,
}

const OPS: &[(&str, u16)] = &[
    ("nop", 0),
    ("mov", 1),
    ("add", 2),
    ("sub", 3),
    ("mad", 4),
    ("mul", 5),
    ("rcp", 6),
    ("rsq", 7),
    ("dp3", 8),
    ("dp4", 9),
    ("min", 10),
    ("max", 11),
    ("slt", 12),
    ("sge", 13),
    ("exp", 14),
    ("log", 15),
    ("lit", 16),
    ("dst", 17),
    ("lrp", 18),
    ("frc", 19),
    ("m4x4", 20),
    ("m4x3", 21),
    ("m3x4", 22),
    ("m3x3", 23),
    ("m3x2", 24),
    ("call", 25),
    ("callnz", 26),
    ("loop", 27),
    ("ret", 28),
    ("endloop", 29),
    ("label", 30),
    ("pow", 32),
    ("crs", 33),
    ("sgn", 34),
    ("abs", 35),
    ("nrm", 36),
    ("sincos", 37),
    ("rep", 38),
    ("endrep", 39),
    ("if", 40),
    ("ifc", 41),
    ("else", 42),
    ("endif", 43),
    ("break", 44),
    ("breakc", 45),
    ("mova", 46),
    ("texcoord", 64),
    ("texcrd", 64),
    ("texkill", 65),
    ("tex", 66),
    ("texld", 66),
    ("texbem", 67),
    ("texbeml", 68),
    ("texreg2ar", 69),
    ("texreg2gb", 70),
    ("texm3x2pad", 71),
    ("texm3x2tex", 72),
    ("texm3x3pad", 73),
    ("texm3x3tex", 74),
    ("texm3x3diff", 75),
    ("texm3x3spec", 76),
    ("texm3x3vspec", 77),
    ("expp", 78),
    ("logp", 79),
    ("cnd", 80),
    ("texreg2rgb", 82),
    ("texdp3tex", 83),
    ("texm3x2depth", 84),
    ("texdp3", 85),
    ("texm3x3", 86),
    ("texdepth", 87),
    ("cmp", 88),
    ("bem", 89),
    ("dp2add", 90),
    ("dsx", 91),
    ("dsy", 92),
    ("texldd", 93),
    ("setp", 94),
    ("texldl", 95),
    ("breakp", 96),
    ("phase", 0xfffd),
];

const USAGES: &[(&str, u32)] = &[
    ("position", 0),
    ("blendweight", 1),
    ("blendindices", 2),
    ("normal", 3),
    ("psize", 4),
    ("texcoord", 5),
    ("tangent", 6),
    ("binormal", 7),
    ("tessfactor", 8),
    ("positiont", 9),
    ("color", 10),
    ("fog", 11),
    ("depth", 12),
    ("sample", 13),
];

fn lane(c: char) -> u32 {
    match c {
        'x' | 'r' => 0,
        'y' | 'g' => 1,
        'z' | 'b' => 2,
        'w' | 'a' => 3,
        _ => panic!("lane {c}"),
    }
}

fn swizzle(s: &str) -> u32 {
    let l: Vec<u32> = s.chars().map(lane).collect();
    (0..4).fold(0, |a, i| a | l[i.min(l.len() - 1)] << (2 * i))
}

fn mask(s: &str) -> u32 {
    s.chars().fold(0, |a, c| a | 1 << lane(c))
}

fn param(ty: u32, num: u32) -> u32 {
    0x8000_0000 | num | (ty & 7) << 28 | (ty & 0x18) << 8
}

impl A {
    fn reg(&self, r: &str) -> (u32, u32) {
        let num = |p: &str| -> u32 {
            r[p.len()..]
                .parse()
                .unwrap_or_else(|_| panic!("register {r}"))
        };
        let vs = self.vertex;
        match r {
            "oPos" => (4, 0),
            "oFog" => (4, 1),
            "oPts" => (4, 2),
            "oDepth" => (9, 0),
            "a0" if vs => (3, 0),
            "aL" => (15, 0),
            "p0" => (19, 0),
            "vPos" => (17, 0),
            "vFace" => (17, 1),
            _ if r.starts_with("oC") => (8, num("oC")),
            _ if r.starts_with("oD") => (5, num("oD")),
            _ if r.starts_with("oT") => (6, num("oT")),
            _ if r.starts_with('o') => (6, num("o")),
            _ if r.starts_with('r') => (0, num("r")),
            _ if r.starts_with('v') => (1, num("v")),
            _ if r.starts_with('c') => (2, num("c")),
            _ if r.starts_with('t') => (3, num("t")),
            _ if r.starts_with('s') => (10, num("s")),
            _ if r.starts_with('i') => (7, num("i")),
            _ if r.starts_with('b') => (14, num("b")),
            _ if r.starts_with('l') => (18, num("l")),
            _ => panic!("register {r}"),
        }
    }

    /// `name[rel + n]` or `name`: register token bits and the optional address token.
    fn regref(&self, s: &str) -> (u32, Option<u32>) {
        if let Some(open) = s.find('[') {
            let name = &s[..open];
            let inner = s[open + 1..s.len() - 1].replace(' ', "");
            let (addr, off) = match inner.split_once('+') {
                Some((a, n)) if a.starts_with('a') => (a.to_string(), n.parse::<u32>().unwrap()),
                Some((n, a)) => (a.to_string(), n.parse::<u32>().unwrap()),
                None => (inner.clone(), 0),
            };
            let (ty, _) = self.reg(&format!("{name}0"));
            let t = param(ty, off) | 1 << 13;
            let (aty, comp) = match addr.split_once('.') {
                Some((a, c)) => (a.to_string(), lane(c.chars().next().unwrap())),
                None => (addr, 0),
            };
            let at = match aty.as_str() {
                "a0" => param(3, 0),
                "aL" => param(15, 0),
                _ => panic!("address register {aty}"),
            } | (comp * 0x55) << 16;
            (t, if self.major >= 2 { Some(at) } else { None })
        } else {
            let (ty, n) = self.reg(s);
            (param(ty, n), None)
        }
    }

    fn src(&self, s: &str) -> Vec<u32> {
        let mut s = s.trim();
        let mut m = 0u32;
        let mut neg = false;
        let mut not = false;
        let mut comp = false;
        if let Some(r) = s.strip_prefix('-') {
            neg = true;
            s = r.trim();
        }
        if let Some(r) = s.strip_prefix('!') {
            not = true;
            s = r;
        }
        if let Some(r) = s.strip_prefix("1-") {
            comp = true;
            s = r.trim();
        }
        // split swizzle (after the last '.' that is not inside brackets)
        let (body, swz) = match s.rfind('.') {
            Some(d) if !s[d..].contains(']') => (&s[..d], Some(&s[d + 1..])),
            _ => (s, None),
        };
        let (body, suffix) = match body.find('_') {
            Some(u) => (&body[..u], Some(&body[u + 1..])),
            None => (body, None),
        };
        if let Some(suf) = suffix {
            m = match (suf, neg) {
                ("bias", false) => 2,
                ("bias", true) => 3,
                ("bx2", false) => 4,
                ("bx2", true) => 5,
                ("x2", false) => 7,
                ("x2", true) => 8,
                ("dz", _) | ("db", _) => 9,
                ("dw", _) | ("da", _) => 10,
                ("abs", false) => 11,
                ("abs", true) => 12,
                _ => panic!("source modifier {suf}"),
            };
        } else if neg {
            m = 1;
        }
        if comp {
            m = 6;
        }
        if not {
            m = 13;
        }
        let (t, addr) = self.regref(body);
        let sw = swz.map_or(0xe4, swizzle);
        let mut v = vec![t | sw << 16 | m << 24];
        v.extend(addr);
        v
    }

    fn dst(&self, s: &str, mods: u32, shift: u32) -> Vec<u32> {
        let s = s.trim();
        let (body, msk) = match s.rfind('.') {
            Some(d) if !s[d..].contains(']') => (&s[..d], mask(&s[d + 1..])),
            _ => (s, 0xf),
        };
        let (t, addr) = self.regref(body);
        let mut v = vec![t | msk << 16 | mods << 20 | shift << 24];
        v.extend(addr);
        v
    }

    fn emit(&mut self, opcode: u32, ctrl: u32, flags: u32, params: Vec<u32>) {
        let len = if self.major >= 2 {
            params.len() as u32
        } else {
            0
        };
        self.out.push(opcode | ctrl << 16 | len << 24 | flags);
        self.out.extend(params);
    }

    fn line(&mut self, l: &str) {
        let mut l = l.trim();
        let mut flags = 0;
        if let Some(r) = l.strip_prefix('+') {
            flags |= 1 << 30;
            l = r.trim();
        }
        let mut pred = None;
        if let Some(r) = l.strip_prefix('(') {
            let close = r.find(')').unwrap();
            pred = Some(r[..close].to_string());
            l = r[close + 1..].trim();
            flags |= 1 << 28;
        }
        let (head, rest) = match l.find(' ') {
            Some(i) => (&l[..i], l[i + 1..].trim()),
            None => (l, ""),
        };
        let args: Vec<&str> = if rest.is_empty() {
            Vec::new()
        } else {
            split_args(rest)
        };
        if head.starts_with("dcl") {
            return self.dcl(head, &args);
        }
        if head.starts_with("def") {
            return self.def(head, &args);
        }
        let mut parts = head.split('_');
        let name = parts.next().unwrap();
        let mut ctrl = 0;
        let mut mods = 0;
        let mut shift = 0u32;
        for p in parts {
            match p {
                "sat" => mods |= 1,
                "pp" => mods |= 2,
                "centroid" => mods |= 4,
                "x2" => shift = 1,
                "x4" => shift = 2,
                "x8" => shift = 3,
                "d2" => shift = 0xf,
                "d4" => shift = 0xe,
                "d8" => shift = 0xd,
                "gt" => ctrl = 1,
                "eq" => ctrl = 2,
                "ge" => ctrl = 3,
                "lt" => ctrl = 4,
                "ne" => ctrl = 5,
                "le" => ctrl = 6,
                _ => panic!("instruction modifier {p} in {l}"),
            }
        }
        let (name, extra_ctrl) = match name {
            "texldp" => ("texld", 1),
            "texldb" => ("texld", 2),
            n => (n, 0),
        };
        ctrl |= extra_ctrl;
        let mut opcode = OPS
            .iter()
            .find(|o| o.0 == name)
            .unwrap_or_else(|| panic!("opcode {name}"))
            .1 as u32;
        if name == "if" && ctrl != 0 {
            opcode = 41;
        }
        let no_dst = matches!(
            name,
            "if" | "ifc"
                | "else"
                | "endif"
                | "rep"
                | "endrep"
                | "loop"
                | "endloop"
                | "break"
                | "breakc"
                | "breakp"
                | "call"
                | "callnz"
                | "label"
                | "ret"
                | "phase"
                | "nop"
        );
        let mut params = Vec::new();
        let mut args = args.into_iter();
        if !no_dst && let Some(d) = args.next() {
            params.extend(self.dst(d, mods, shift));
        }
        if let Some(p) = pred {
            params.extend(self.src(&p));
        }
        for a in args {
            params.extend(self.src(a));
        }
        self.emit(opcode, ctrl, flags, params);
    }

    fn dcl(&mut self, head: &str, args: &[&str]) {
        let mut parts: Vec<&str> = head.split('_').skip(1).collect();
        let mut mods = 0;
        parts.retain(|p| match *p {
            "centroid" => {
                mods |= 4;
                false
            }
            "pp" => {
                mods |= 2;
                false
            }
            _ => true,
        });
        let mut usage_tok = 0x8000_0000u32;
        if let Some(p) = parts.first() {
            match *p {
                "2d" => usage_tok |= 2 << 27,
                "cube" => usage_tok |= 3 << 27,
                "volume" => usage_tok |= 4 << 27,
                u => {
                    let (name, idx) = match u.find(|c: char| c.is_ascii_digit()) {
                        Some(k) => (&u[..k], u[k..].parse::<u32>().unwrap()),
                        None => (u, 0),
                    };
                    let usage = USAGES
                        .iter()
                        .find(|x| x.0 == name)
                        .unwrap_or_else(|| panic!("usage {name}"))
                        .1;
                    usage_tok |= usage | idx << 16;
                }
            }
        }
        let d = self.dst(args[0], mods, 0);
        let mut params = vec![usage_tok];
        params.extend(d);
        self.emit(31, 0, 0, params);
    }

    fn def(&mut self, head: &str, args: &[&str]) {
        let d = self.dst(args[0], 0, 0);
        let mut params = d;
        let (opcode, vals): (u32, Vec<u32>) = match head {
            "def" => (
                81,
                args[1..]
                    .iter()
                    .map(|v| v.trim().parse::<f32>().unwrap().to_bits())
                    .collect(),
            ),
            "defi" => (
                48,
                args[1..]
                    .iter()
                    .map(|v| v.trim().parse::<i32>().unwrap() as u32)
                    .collect(),
            ),
            "defb" => (47, vec![u32::from(matches!(args[1].trim(), "true" | "1"))]),
            _ => panic!("{head}"),
        };
        params.extend(vals);
        self.emit(opcode, 0, 0, params);
    }
}

/// Split on commas outside brackets.
fn split_args(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out
}
