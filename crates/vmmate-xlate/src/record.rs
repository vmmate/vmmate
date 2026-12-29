//! What a cached translation holds, and its bounded codec.
//!
//! Every field of vmmate-gpu's `Shader` that comes from translating the bytecode (the MSL and the
//! reflection the executor binds by), in plain types: vmmate-gpu maps its Metal and translator enums
//! to the bytes here (`shader.rs`, `Shader::record` / `Shader::from_record`). What is not here is
//! rebuilt from the bytecode on a hit (the slot map, the variant inputs) or never cached (the pipeline
//! index, compiled functions). Decoding reads exactly the encoded length, bounds every list and
//! string, and [`ShaderRecord::validate`] applies the ranges a fresh translation is checked against.

/// Constant buffer slots per stage (vmmate-gpu `CB_SLOTS`).
pub const CB_SLOTS: usize = 14;
/// Bound on every list (inputs, textures, UAVs, SRV buffers).
pub const MAX_LIST: usize = 1024;
/// Bound on names (entry points, semantics).
pub const MAX_NAME: usize = 1024;
/// Bound on the MSL source.
pub const MAX_SOURCE: usize = crate::cache::MAX_PAYLOAD;
/// Record format (part of the cache key's options, so a change never reads old records).
pub const FORMAT: u32 = 2;
/// Shader input / output registers (v#, o#) a translation accepts.
pub const MAX_IO_REGISTERS: u32 = 32;
/// The only preprocessor lines the translators write (vmmate-dxbc and vmmate-dxil MSL headers).
pub const MSL_DIRECTIVES: &[&str] = &["#include <metal_stdlib>", "#include <simd/simd.h>"];

/// Whether MSL from a cached record is free of everything the Metal compiler's preprocessor could
/// act on beyond the translators' own headers, so a forged record cannot `#include` a host path,
/// `#pragma` or `#line` anything. Outside comments: `#` only as a whole line
/// of [`MSL_DIRECTIVES`] (no leading space); no digraph `%:`, no `_Pragma`, `__pragma` or
/// `__has_include`, no `import` word, no string or character literal. Anywhere, comments
/// included: no `??` (a trigraph `??/` is a backslash that can splice `*/` and end a comment
/// early), no backslash (line splices), no control character but tab and LF (clang ends a line at a lone CR, which would end
/// a `//` comment this scan still counts), ASCII only. Strict on purpose: the
/// translators emit none of these (tested over the corpora), so anything else is a forgery.
pub fn plain_msl(src: &str) -> bool {
    let b = src.as_bytes();
    if src.contains("??")
        || b.iter()
            .any(|&c| c == b'\\' || c >= 0x80 || (c < 0x20 && !matches!(c, b'\t' | b'\n')))
    {
        return false;
    }
    let mut code = String::with_capacity(b.len());
    let (mut i, mut line_start) = (0usize, true);
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            // a line comment: to the end of the line
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let Some(end) = src[i + 2..].find("*/") else {
                return false;
            };
            i += 2 + end + 2;
            // a comment is a space (a directive after it is not at a line start)
            code.push(' ');
            line_start = false;
            continue;
        }
        if c == b'#' {
            let end = src[i..].find('\n').map_or(b.len(), |n| i + n);
            let line = &src[i..end];
            if !line_start || !MSL_DIRECTIVES.contains(&line) {
                return false;
            }
            i = end;
            continue;
        }
        if matches!(c, b'"' | b'\'') {
            return false;
        }
        line_start = c == b'\n';
        code.push(c as char);
        i += 1;
    }
    let import = code.match_indices("import").any(|(at, _)| {
        let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        !(at > 0 && word(code.as_bytes()[at - 1]))
            && !code.as_bytes().get(at + 6).is_some_and(|&c| word(c))
    });
    !import
        && !["%:", "_Pragma", "__pragma", "__has_include"]
            .iter()
            .any(|t| code.contains(t))
}

/// A vertex shader input (vmmate-dxbc `VertexInput`); `component` 0 float, 1 uint, 2 sint.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Input {
    pub semantic: String,
    pub semantic_index: u32,
    pub register: u32,
    pub attribute: u32,
    pub mask: u8,
    pub used: u8,
    pub component: u8,
}

/// A UAV slot: `kind` 0 words (raw / structured), 1 typed (`texture_type` and `component` apply).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Uav {
    pub register: u8,
    pub kind: u8,
    pub texture_type: u8,
    pub component: u8,
}

/// A geometry shader's declarations (vmmate-dxbc `GsInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Gs {
    pub input_vertices: u32,
    pub output_class: u32,
    pub max_vertices: u32,
    pub instances: u32,
    pub outputs: u32,
}

/// The cached description of one translated shader. `stage`: 0 vertex, 1 pixel, 2 compute,
/// 3 geometry, 4 hull, 5 domain. Texture types are Metal's `MTLTextureType` values.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShaderRecord {
    pub stage: u8,
    pub dxil: bool,
    pub inputs: Vec<Input>,
    pub cbuffers: u16,
    pub cb_bytes: [u32; CB_SLOTS],
    pub textures: u128,
    pub texture_types: Vec<(u8, u8)>,
    pub uint_textures: u128,
    pub sint_textures: u128,
    pub depth_textures: u128,
    pub samplers: u16,
    pub comparison_samplers: u16,
    pub writes_layer: bool,
    pub color_outputs: u8,
    pub uavs: Vec<Uav>,
    pub optional_uavs: u32,
    pub uav_sizes: bool,
    pub uav_counters: u8,
    pub srv_buffers: Vec<(u8, u8)>,
    pub threads: [u32; 3],
    /// The executor cannot bind a resource kind (multisampled texture arrays).
    pub unsupported: bool,
    pub heap_args: bool,
    pub heap_uavs: bool,
    pub tex_record: bool,
    pub entry: String,
    pub source: String,
    pub gs: Option<Gs>,
    /// DXIL: the translation options' `srv_buffers` (variants translate with the same options).
    pub dxil_srv_buffers: bool,
    /// (texture register, sampler register) pairs the shader samples (format 2; vmmate-dxbc
    /// `ShaderResources::sample_pairs`).
    pub sample_pairs: Vec<(u8, u8)>,
}

/// The ranges [`ShaderRecord::validate`] checks: slot counts of the executor's binding model.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// UAV registers (typed ones included).
    pub uavs: u8,
    /// Raw / structured UAV registers, and the buffer slots SRV buffers may take.
    pub raw_uavs: u8,
    pub max_vertex_attributes: u32,
    pub max_threads_per_group: u32,
    /// Geometry shaders: the most vertices one invocation may emit (a Metal mesh's limit).
    pub max_gs_vertices: u32,
    /// The Metal texture types a record may name.
    pub texture_types: &'static [u8],
}

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn b(&mut self, v: bool) {
        self.0.push(v as u8);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u128(&mut self, v: u128) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn len(&mut self, n: usize) {
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
    }
    fn str(&mut self, s: &str) {
        self.len(s.len());
        self.0.extend_from_slice(s.as_bytes());
    }
}

struct R<'a>(&'a [u8]);

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn arr<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.arr::<1>()?[0])
    }
    fn b(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.arr()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.arr()?))
    }
    fn u128(&mut self) -> Option<u128> {
        Some(u128::from_le_bytes(self.arr()?))
    }
    fn len(&mut self, max: usize) -> Option<usize> {
        let n = self.u32()? as usize;
        (n <= max).then_some(n)
    }
    fn str(&mut self, max: usize) -> Option<String> {
        let n = self.len(max)?;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn list<T>(&mut self, mut f: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let n = self.len(MAX_LIST)?;
        // each element takes at least one byte: never reserve past the input
        let mut v = Vec::with_capacity(n.min(self.0.len()));
        for _ in 0..n {
            v.push(f(self)?);
        }
        Some(v)
    }
}

impl ShaderRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::with_capacity(256 + self.source.len()));
        w.u32(FORMAT);
        w.u8(self.stage);
        w.b(self.dxil);
        w.len(self.inputs.len());
        for i in &self.inputs {
            w.str(&i.semantic);
            w.u32(i.semantic_index);
            w.u32(i.register);
            w.u32(i.attribute);
            w.u8(i.mask);
            w.u8(i.used);
            w.u8(i.component);
        }
        w.u16(self.cbuffers);
        for &b in &self.cb_bytes {
            w.u32(b);
        }
        w.u128(self.textures);
        w.len(self.texture_types.len());
        for &(r, t) in &self.texture_types {
            w.u8(r);
            w.u8(t);
        }
        w.u128(self.uint_textures);
        w.u128(self.sint_textures);
        w.u128(self.depth_textures);
        w.u16(self.samplers);
        w.u16(self.comparison_samplers);
        w.b(self.writes_layer);
        w.u8(self.color_outputs);
        w.len(self.uavs.len());
        for u in &self.uavs {
            w.u8(u.register);
            w.u8(u.kind);
            w.u8(u.texture_type);
            w.u8(u.component);
        }
        w.u32(self.optional_uavs);
        w.b(self.uav_sizes);
        w.u8(self.uav_counters);
        w.len(self.srv_buffers.len());
        for &(r, s) in &self.srv_buffers {
            w.u8(r);
            w.u8(s);
        }
        for &t in &self.threads {
            w.u32(t);
        }
        w.b(self.unsupported);
        w.b(self.heap_args);
        w.b(self.heap_uavs);
        w.b(self.tex_record);
        w.str(&self.entry);
        w.str(&self.source);
        match &self.gs {
            None => w.u8(0),
            Some(g) => {
                w.u8(1);
                for v in [
                    g.input_vertices,
                    g.output_class,
                    g.max_vertices,
                    g.instances,
                    g.outputs,
                ] {
                    w.u32(v);
                }
            }
        }
        w.b(self.dxil_srv_buffers);
        w.len(self.sample_pairs.len());
        for &(t, s) in &self.sample_pairs {
            w.u8(t);
            w.u8(s);
        }
        w.0
    }

    /// The record `encode` wrote, or None (wrong format, out of bounds, trailing bytes). Never
    /// panics; allocates at most about the input's size.
    pub fn decode(bytes: &[u8]) -> Option<ShaderRecord> {
        let mut r = R(bytes);
        if r.u32()? != FORMAT {
            return None;
        }
        let stage = r.u8()?;
        let dxil = r.b()?;
        let inputs = r.list(|r| {
            Some(Input {
                semantic: r.str(MAX_NAME)?,
                semantic_index: r.u32()?,
                register: r.u32()?,
                attribute: r.u32()?,
                mask: r.u8()?,
                used: r.u8()?,
                component: r.u8()?,
            })
        })?;
        let cbuffers = r.u16()?;
        let mut cb_bytes = [0u32; CB_SLOTS];
        for b in &mut cb_bytes {
            *b = r.u32()?;
        }
        let textures = r.u128()?;
        let texture_types = r.list(|r| Some((r.u8()?, r.u8()?)))?;
        let uint_textures = r.u128()?;
        let sint_textures = r.u128()?;
        let depth_textures = r.u128()?;
        let samplers = r.u16()?;
        let comparison_samplers = r.u16()?;
        let writes_layer = r.b()?;
        let color_outputs = r.u8()?;
        let uavs = r.list(|r| {
            Some(Uav {
                register: r.u8()?,
                kind: r.u8()?,
                texture_type: r.u8()?,
                component: r.u8()?,
            })
        })?;
        let optional_uavs = r.u32()?;
        let uav_sizes = r.b()?;
        let uav_counters = r.u8()?;
        let srv_buffers = r.list(|r| Some((r.u8()?, r.u8()?)))?;
        let threads = [r.u32()?, r.u32()?, r.u32()?];
        let unsupported = r.b()?;
        let heap_args = r.b()?;
        let heap_uavs = r.b()?;
        let tex_record = r.b()?;
        let entry = r.str(MAX_NAME)?;
        let source = r.str(MAX_SOURCE)?;
        let gs = match r.u8()? {
            0 => None,
            1 => Some(Gs {
                input_vertices: r.u32()?,
                output_class: r.u32()?,
                max_vertices: r.u32()?,
                instances: r.u32()?,
                outputs: r.u32()?,
            }),
            _ => return None,
        };
        let dxil_srv_buffers = r.b()?;
        let sample_pairs = r.list(|r| Some((r.u8()?, r.u8()?)))?;
        if !r.0.is_empty() {
            return None;
        }
        Some(ShaderRecord {
            stage,
            dxil,
            inputs,
            cbuffers,
            cb_bytes,
            textures,
            texture_types,
            uint_textures,
            sint_textures,
            depth_textures,
            samplers,
            comparison_samplers,
            writes_layer,
            color_outputs,
            uavs,
            optional_uavs,
            uav_sizes,
            uav_counters,
            srv_buffers,
            threads,
            unsupported,
            heap_args,
            heap_uavs,
            tex_record,
            entry,
            source,
            gs,
            dxil_srv_buffers,
            sample_pairs,
        })
    }

    /// The ranges a fresh translation is held to (vmmate-gpu shader.rs): stage, registers and
    /// slots, attribute indices and masks, thread group size, component classes, texture types,
    /// constant buffer sizes, an entry point.
    pub fn validate(&self, l: &Limits) -> bool {
        let comp = |c: u8| c <= 2;
        let ty = |t: u8| l.texture_types.contains(&t);
        let threads_ok = if self.stage == 2 {
            !self.threads.contains(&0)
                && self
                    .threads
                    .iter()
                    .try_fold(1u32, |a, &v| a.checked_mul(v))
                    .is_some_and(|n| n <= l.max_threads_per_group)
        } else {
            self.threads == [0; 3]
        };
        self.stage <= 5
            && threads_ok
            && !self.entry.is_empty()
            && self.cbuffers < 1 << CB_SLOTS
            && self.cb_bytes.iter().all(|&b| b <= 65536)
            && self.inputs.iter().all(|i| {
                i.register < MAX_IO_REGISTERS
                    && i.attribute < l.max_vertex_attributes
                    && i.mask <= 0xf
                    && i.used <= 0xf
                    && comp(i.component)
            })
            && self.texture_types.iter().all(|&(r, t)| r < 128 && ty(t))
            && self.uavs.iter().all(|u| {
                u.register < l.uavs
                    && match u.kind {
                        0 => u.register < l.raw_uavs,
                        1 => ty(u.texture_type) && comp(u.component),
                        _ => false,
                    }
            })
            && (l.uavs >= 32 || self.optional_uavs >> l.uavs == 0)
            && self
                .srv_buffers
                .iter()
                .all(|&(r, s)| r < 128 && s < l.raw_uavs)
            && self.sample_pairs.iter().all(|&(t, s)| t < 128 && s < 16)
            && self.gs.is_none_or(|g| {
                (1..=6).contains(&g.input_vertices)
                    && (1..=3).contains(&g.output_class)
                    && (1..=l.max_gs_vertices).contains(&g.max_vertices)
                    && (1..=32).contains(&g.instances)
                    && (1..=MAX_IO_REGISTERS).contains(&g.outputs)
            })
            && plain_msl(&self.source)
    }
}

#[cfg(test)]
pub(crate) fn sample() -> ShaderRecord {
    ShaderRecord {
        stage: 1,
        dxil: true,
        inputs: vec![Input {
            semantic: "TEXCOORD".into(),
            semantic_index: 1,
            register: 2,
            attribute: 2,
            mask: 0x3,
            used: 0x1,
            component: 0,
        }],
        cbuffers: 0b101,
        cb_bytes: [16, 0, 4096, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        textures: 0b11,
        texture_types: vec![(0, 2), (1, 5)],
        uint_textures: 0b10,
        sint_textures: 0,
        depth_textures: 1,
        samplers: 1,
        comparison_samplers: 1,
        writes_layer: false,
        color_outputs: 0b1,
        uavs: vec![
            Uav {
                register: 0,
                kind: 0,
                texture_type: 0,
                component: 0,
            },
            Uav {
                register: 17,
                kind: 1,
                texture_type: 3,
                component: 1,
            },
        ],
        optional_uavs: 0,
        uav_sizes: true,
        uav_counters: 1,
        srv_buffers: vec![(4, 3)],
        threads: [0; 3],
        unsupported: false,
        heap_args: true,
        heap_uavs: false,
        tex_record: true,
        entry: "main0".into(),
        source: "#include <metal_stdlib>\nfragment float4 main0() { return 0; }\n".into(),
        gs: Some(Gs {
            input_vertices: 3,
            output_class: 3,
            max_vertices: 6,
            instances: 1,
            outputs: 4,
        }),
        dxil_srv_buffers: true,
        sample_pairs: vec![(0, 0), (1, 0)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const LIMITS: Limits = Limits {
        uavs: 32,
        raw_uavs: 16,
        max_vertex_attributes: 31,
        max_threads_per_group: 1024,
        max_gs_vertices: 256,
        texture_types: &[2, 3, 4, 5, 6, 7, 9],
    };

    #[test]
    fn round_trip_and_exact_length() {
        let s = sample();
        let e = s.encode();
        assert_eq!(ShaderRecord::decode(&e), Some(s.clone()));
        assert!(s.validate(&LIMITS));
        let d = ShaderRecord::default();
        assert_eq!(ShaderRecord::decode(&d.encode()), Some(d));
        let mut long = e.clone();
        long.push(0);
        assert_eq!(ShaderRecord::decode(&long), None, "trailing bytes");
        for n in 0..e.len() {
            assert_eq!(ShaderRecord::decode(&e[..n]), None, "truncated at {n}");
        }
    }

    #[test]
    fn mutations_never_panic_and_stay_bounded() {
        let e = sample().encode();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let mut m = e.clone();
            for _ in 0..1 + next() % 4 {
                let i = (next() % m.len() as u64) as usize;
                m[i] = next() as u8;
            }
            if next() % 8 == 0 {
                m.truncate((next() % m.len() as u64) as usize);
            }
            if let Some(r) = ShaderRecord::decode(&m) {
                // a decoded record re-encodes to the same bytes
                assert_eq!(r.encode(), m);
                let _ = r.validate(&LIMITS);
            }
        }
        // huge declared lengths are refused before any allocation
        let mut m = FORMAT.to_le_bytes().to_vec();
        m.extend_from_slice(&[0, 0]);
        m.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(ShaderRecord::decode(&m), None);
    }

    #[test]
    fn plain_msl_keeps_the_translators_headers_and_refuses_every_directive_trick() {
        let head = "#include <metal_stdlib>\n#include <simd/simd.h>\nusing namespace metal;\n";
        for ok in [
            "",
            head,
            &format!(
                "{head}// cb#0, t#3: \"quoted\" and it's fine in a comment\nfloat4 f() {{ return 0; }}\n"
            ),
            &format!("{head}/* # \"x\" %: ? ? _Pragma import */ int a = 5 % 3;\n"),
            "float important; int imports; int reimport;\n",
        ] {
            assert!(plain_msl(ok), "{ok:?}");
        }
        for bad in [
            "#include \"/etc/hosts\"\n",
            "#include </Users/x/secret.h>\n",
            "#pragma clang diagnostic ignored \"-Wall\"\n",
            "#line 1 \"x\"\n",
            "#define X 1\n",
            " #include <metal_stdlib>\n",
            "\t#include <metal_stdlib>\n",
            "/**/#include <metal_stdlib>\n",
            "#include <metal_stdlib> // x\n",
            "#  include <metal_stdlib>\n",
            "int a; #include <metal_stdlib>\n",
            "%:include \"/etc/hosts\"\n",
            "%:%:\n",
            "??=include \"/etc/hosts\"\n",
            "_Pragma(\"once\")\n",
            "#if __has_include(<x>)\n#endif\n",
            "#inc\\\nlude <x>\n",
            "// a comment \\\n#include <x>\n",
            "constant char *s = \"#include\";\n",
            "char c = '#';\n",
            "/* unterminated\n#include <x>\n",
            "int a;\u{0}\n",
            "int é;\n",
            "\u{c}#include <x>\n",
            "// comment\r#include \"/etc/hosts\"\n",
            "// comment\r%:include <x>\n",
            "#include <metal_stdlib>\r\nusing namespace metal;\r\n",
            "/* *??/\n/\n#include \"/etc/hosts\"\n/* */\n",
            "// ??/\n#include <x>\n",
            "/* ?? */\n",
            "__pragma(once)\n",
            "import <x>;\n",
            "int a; import\t\"/etc/hosts\";\n",
        ] {
            assert!(!plain_msl(bad), "{bad:?}");
        }
    }

    #[test]
    fn validate_refuses_out_of_range_fields() {
        let ok = sample();
        type Mutation = Box<dyn Fn(&mut ShaderRecord)>;
        let bad: Vec<Mutation> = vec![
            Box::new(|r| r.stage = 6),
            Box::new(|r| r.entry.clear()),
            Box::new(|r| r.cb_bytes[0] = 65537),
            Box::new(|r| r.cbuffers = 1 << 14),
            Box::new(|r| r.inputs[0].attribute = 31),
            Box::new(|r| r.inputs[0].mask = 0x10),
            Box::new(|r| r.inputs[0].component = 3),
            Box::new(|r| r.texture_types[0].0 = 128),
            Box::new(|r| r.texture_types[0].1 = 1),
            Box::new(|r| r.uavs[0].register = 16),
            Box::new(|r| r.uavs[1].register = 32),
            Box::new(|r| r.uavs[1].kind = 2),
            Box::new(|r| r.uavs[1].texture_type = 8),
            Box::new(|r| r.srv_buffers[0].1 = 16),
            Box::new(|r| r.sample_pairs[0].0 = 128),
            Box::new(|r| r.sample_pairs[1].1 = 16),
            Box::new(|r| r.threads = [1, 0, 0]),
            Box::new(|r| {
                r.stage = 2;
                r.threads = [32, 32, 2];
            }),
            Box::new(|r| {
                r.stage = 2;
                r.threads = [0, 1, 1];
            }),
            Box::new(|r| r.gs.as_mut().unwrap().input_vertices = 0),
            Box::new(|r| r.gs.as_mut().unwrap().instances = 0),
            Box::new(|r| r.gs.as_mut().unwrap().instances = 33),
            Box::new(|r| r.gs.as_mut().unwrap().max_vertices = 0),
            Box::new(|r| r.gs.as_mut().unwrap().max_vertices = 257),
            Box::new(|r| r.gs.as_mut().unwrap().outputs = 0),
            Box::new(|r| r.gs.as_mut().unwrap().outputs = 33),
            Box::new(|r| r.inputs[0].register = 32),
            Box::new(|r| r.source = "#include \"/etc/hosts\"\n".into()),
        ];
        for (i, f) in bad.iter().enumerate() {
            let mut r = ok.clone();
            f(&mut r);
            assert!(!r.validate(&LIMITS), "mutation {i} accepted");
        }
        let mut g = ok.clone();
        g.gs = Some(Gs {
            input_vertices: 1,
            output_class: 1,
            max_vertices: 256,
            instances: 32,
            outputs: 32,
        });
        g.inputs[0].register = 31;
        assert!(g.validate(&LIMITS), "the bounds themselves pass");
        let mut cs = ok.clone();
        cs.stage = 2;
        cs.threads = [8, 8, 16];
        assert!(cs.validate(&LIMITS));
    }
}
