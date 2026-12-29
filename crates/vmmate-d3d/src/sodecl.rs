//! Stream-output declarations (CreateGeometryShaderWithStreamOutput): D3D11's validation
//! and their resolution against the shader's output signature into the executor's entries
//! (protocol 1.7 `CreateStreamOutput`). Platform-independent and host-tested; the COM layer
//! only copies the app's structs in.

use vmmate_dxbc::SigElement;
use vmmate_gpucmd::cmd::SoDecl;

/// D3D11_SO_NO_RASTERIZED_STREAM.
pub const NO_RASTERIZED_STREAM: u32 = 0xffff_ffff;
/// D3D11_SO_STREAM_COUNT, D3D11_SO_BUFFER_SLOT_COUNT.
const STREAMS: u32 = 4;
const SLOTS: usize = 4;
/// D3D11_SO_STREAM_COUNT * D3D11_SO_OUTPUT_COMPONENT_COUNT.
const MAX_ENTRIES: usize = 512;
/// D3D11_SO_BUFFER_MAX_STRIDE_IN_BYTES.
const MAX_STRIDE: u32 = 2048;
/// D3D_FEATURE_LEVEL_11_0.
const FL11: u32 = 0xb000;

/// One D3D11_SO_DECLARATION_ENTRY (`semantic` None: a gap).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub stream: u32,
    pub semantic: Option<String>,
    pub index: u32,
    pub start: u8,
    pub count: u8,
    pub slot: u8,
}

/// A validated declaration: the executor's entries (stream 0, in order) and strides.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub entries: Vec<SoDecl>,
    pub strides: [u32; SLOTS],
    /// Stream 0 is rasterized.
    pub rasterize: bool,
}

/// What a call passes: `declared` false for a null pDeclaration (entries then empty).
pub struct Request<'a> {
    pub declared: bool,
    pub entries: &'a [Entry],
    pub strides: &'a [u32],
    pub rasterized: u32,
    /// The device's D3D_FEATURE_LEVEL.
    pub level: u32,
    /// The bytecode is a geometry shader (else a vertex shader).
    pub geometry: bool,
}

/// Validates a stream-output declaration as D3D11 does and resolves it against
/// `outputs` (the shader's output signature). Err: why it is E_INVALIDARG.
pub fn resolve(r: &Request<'_>, outputs: &[SigElement]) -> Result<Resolved, &'static str> {
    let fl11 = r.level >= FL11;
    if r.entries.len() > MAX_ENTRIES {
        return Err("too many entries");
    }
    if r.declared && r.entries.is_empty() {
        return Err("a declaration without entries");
    }
    if !r.geometry && r.entries.is_empty() {
        return Err("a vertex shader without a declaration");
    }
    if r.rasterized != NO_RASTERIZED_STREAM && r.rasterized >= STREAMS {
        return Err("rasterized stream");
    }
    if !fl11 {
        if r.rasterized != 0 {
            return Err("rasterized stream below feature level 11");
        }
        if r.strides.len() > 1 || (!r.strides.is_empty() && r.entries.is_empty()) {
            return Err("buffer strides below feature level 11");
        }
    }
    if r.strides.len() > SLOTS {
        return Err("buffer stride count");
    }
    for e in r.entries {
        if e.stream >= STREAMS || (e.stream != 0 && !fl11) {
            return Err("stream");
        }
        if usize::from(e.slot) >= SLOTS {
            return Err("output slot");
        }
        match &e.semantic {
            None => {
                if e.index != 0 || e.start != 0 || e.count == 0 {
                    return Err("gap");
                }
            }
            Some(_) => {
                if e.count == 0 || e.start > 3 || u32::from(e.start) + u32::from(e.count) > 4 {
                    return Err("component range");
                }
            }
        }
    }
    // an output's components may be streamed once
    for (i, a) in r.entries.iter().enumerate() {
        let Some(na) = &a.semantic else { continue };
        for b in &r.entries[i + 1..] {
            let Some(nb) = &b.semantic else { continue };
            if a.stream == b.stream
                && na.eq_ignore_ascii_case(nb)
                && a.index == b.index
                && a.start < b.start + b.count
                && b.start < a.start + a.count
            {
                return Err("overlapping entries");
            }
        }
    }
    let mut strides = [0u32; SLOTS];
    for stream in 0..STREAMS {
        let (mut bytes, mut count, mut gaps) = ([0u32; SLOTS], [0u32; SLOTS], [0u32; SLOTS]);
        for e in r.entries.iter().filter(|e| e.stream == stream) {
            let s = usize::from(e.slot);
            bytes[s] += 4 * u32::from(e.count);
            count[s] += 1;
            gaps[s] += u32::from(e.semantic.is_none());
        }
        for s in 0..SLOTS {
            if count[s] == 0 {
                continue;
            }
            if count[s] == gaps[s] {
                return Err("a slot with only gaps");
            }
            if !r.strides.is_empty() {
                let Some(&st) = r.strides.get(s) else {
                    return Err("no stride for a slot");
                };
                if st < bytes[s] || st % 4 != 0 || st > MAX_STRIDE {
                    return Err("stride");
                }
            }
            if bytes[s] > MAX_STRIDE {
                return Err("slot size");
            }
        }
        // below 11_0: one slot with any entries, or one entry in each of several slots
        if stream == 0
            && !fl11
            && count.iter().filter(|&&c| c > 0).count() > 1
            && count.iter().any(|&c| c > 1)
        {
            return Err("several entries per slot with several slots");
        }
    }
    let mut out = Vec::new();
    for e in r.entries {
        let Some(name) = &e.semantic else {
            if e.stream == 0 {
                let mut left = u32::from(e.count);
                while left > 0 {
                    let n = left.min(255);
                    out.push(SoDecl {
                        register: 0xff,
                        lane: 0,
                        count: n as u8,
                        slot: e.slot,
                    });
                    left -= n;
                }
            }
            continue;
        };
        let stream = if r.geometry { e.stream } else { 0 };
        if !r.geometry && e.stream != 0 {
            return Err("a vertex shader has stream 0 only");
        }
        let Some(el) = outputs.iter().find(|o| {
            o.stream == stream
                && o.semantic.eq_ignore_ascii_case(name)
                && o.semantic_index == e.index
        }) else {
            return Err("no such output");
        };
        if el.mask == 0 || el.register >= 32 {
            return Err("output without components");
        }
        let first = el.mask.trailing_zeros();
        let width = 8 - el.mask.leading_zeros() - first;
        if u32::from(e.start) + u32::from(e.count) > width {
            return Err("components outside the output");
        }
        if e.stream == 0 {
            out.push(SoDecl {
                register: el.register as u8,
                lane: (first + u32::from(e.start)) as u8,
                count: e.count,
                slot: e.slot,
            });
        }
    }
    for (s, st) in strides.iter_mut().enumerate() {
        *st = r.strides.get(s).copied().unwrap_or(0);
    }
    Ok(Resolved {
        entries: out,
        strides,
        rasterize: r.rasterized == 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(name: &str, index: u32, register: u32, mask: u8) -> SigElement {
        SigElement {
            semantic: name.into(),
            semantic_index: index,
            system_value: u32::from(name.eq_ignore_ascii_case("sv_position")),
            component_type: 3,
            register,
            mask,
            rw_mask: 0,
            stream: 0,
            min_precision: 0,
        }
    }

    /// position (r0), a float4 (r1), a float3 (r2), a float2 (r3.xy), a float (r3.z).
    fn outputs() -> Vec<SigElement> {
        vec![
            el("SV_Position", 0, 0, 0xf),
            el("VALUE", 1, 1, 0xf),
            el("value", 2, 2, 0x7),
            el("VaLuE", 3, 3, 0x3),
            el("VALUE", 4, 3, 0x4),
        ]
    }

    fn e(semantic: Option<&str>, index: u32, start: u8, count: u8, slot: u8) -> Entry {
        Entry {
            stream: 0,
            semantic: semantic.map(Into::into),
            index,
            start,
            count,
            slot,
        }
    }

    fn check(entries: &[Entry], strides: &[u32], level: u32) -> Result<Resolved, &'static str> {
        resolve(
            &Request {
                declared: true,
                entries,
                strides,
                rasterized: if level >= FL11 {
                    NO_RASTERIZED_STREAM
                } else {
                    0
                },
                level,
                geometry: true,
            },
            &outputs(),
        )
    }

    #[test]
    fn resolves_registers_lanes_and_gaps() {
        let r = check(
            &[
                e(Some("sv_position"), 0, 0, 4, 0),
                e(None, 0, 0, 2, 0),
                e(Some("value"), 4, 0, 1, 1),
                e(Some("value"), 3, 1, 1, 1),
            ],
            &[],
            FL11,
        )
        .unwrap();
        let d = |register, lane, count, slot| SoDecl {
            register,
            lane,
            count,
            slot,
        };
        assert_eq!(
            r.entries,
            [
                d(0, 0, 4, 0),
                d(0xff, 0, 2, 0),
                d(3, 2, 1, 1),
                d(3, 1, 1, 1)
            ]
        );
        assert!(!r.rasterize);
    }

    #[test]
    fn rejects_what_d3d11_rejects() {
        let bad: &[(&[Entry], &str)] = &[
            (&[e(Some("VALUE"), 0, 0, 4, 0)], "missing output"),
            (&[e(Some("VALUE_"), 1, 0, 4, 0)], "missing output"),
            (&[e(Some("VALUE"), 2, 0, 4, 0)], "past a float3"),
            (&[e(Some("VALUE"), 4, 0, 2, 0)], "past a float"),
            (&[e(Some("VALUE"), 3, 2, 1, 0)], "past a float2"),
            (&[e(Some("VALUE"), 1, 4, 1, 0)], "start 4"),
            (&[e(Some("VALUE"), 1, 0, 0, 0)], "no components"),
            (&[e(Some("VALUE"), 1, 0, 4, 4)], "slot 4"),
            (
                &[e(Some("VALUE"), 1, 0, 4, 0), e(None, 0, 1, 2, 0)],
                "gap start",
            ),
            (
                &[e(Some("VALUE"), 1, 0, 4, 0), e(None, 1, 0, 2, 0)],
                "gap index",
            ),
            (
                &[e(Some("VALUE"), 1, 0, 4, 0), e(None, 0, 0, 0, 0)],
                "empty gap",
            ),
            (
                &[e(Some("VALUE"), 1, 0, 4, 0), e(None, 0, 0, 2, 1)],
                "gaps only",
            ),
            (
                &[e(Some("VALUE"), 1, 0, 4, 0), e(Some("value"), 1, 3, 1, 1)],
                "overlap",
            ),
        ];
        for (entries, why) in bad {
            assert!(check(entries, &[64; 4], FL11).is_err(), "{why}");
        }
        let mut s1 = e(Some("VALUE"), 1, 0, 4, 0);
        s1.stream = 1;
        assert!(check(&[s1], &[], FL11).is_err(), "no stream-1 outputs");
    }

    #[test]
    fn strides_and_slots() {
        let one = [e(Some("sv_position"), 0, 0, 4, 0)];
        assert!(check(&one, &[16], FL11).is_ok());
        assert!(check(&one, &[12], FL11).is_err(), "smaller than the slot");
        assert!(check(&one, &[18], FL11).is_err(), "not a multiple of 4");
        assert!(
            check(&one, &[16, 63], FL11).is_ok(),
            "an unused slot's stride"
        );
        let two = [e(Some("VALUE"), 1, 0, 4, 0), e(Some("VALUE"), 2, 0, 3, 2)];
        assert!(check(&two, &[16, 0, 12], FL11).is_ok());
        assert!(
            check(&two, &[16, 0], FL11).is_err(),
            "slot 2 without a stride"
        );
        // 10_0: several slots take one entry each
        assert!(check(&two, &[], 0xa000).is_ok());
        let three = [
            e(Some("VALUE"), 1, 0, 4, 0),
            e(Some("VALUE"), 3, 0, 2, 0),
            e(Some("VALUE"), 2, 0, 3, 1),
        ];
        assert!(check(&three, &[], FL11).is_ok());
        assert!(check(&three, &[], 0xa000).is_err());
        assert!(
            check(&one, &[16, 16], 0xa000).is_err(),
            "one stride below 11_0"
        );
    }

    #[test]
    fn declarations_and_rasterized_streams() {
        let base = |declared,
                    entries: &'static [Entry],
                    strides: &'static [u32],
                    rasterized,
                    level,
                    geometry| Request {
            declared,
            entries,
            strides,
            rasterized,
            level,
            geometry,
        };
        let out = outputs();
        static ONE: [Entry; 0] = [];
        assert!(
            resolve(
                &base(false, &ONE, &[], NO_RASTERIZED_STREAM, FL11, true),
                &out
            )
            .is_ok()
        );
        assert!(
            resolve(
                &base(false, &ONE, &[64], NO_RASTERIZED_STREAM, FL11, true),
                &out
            )
            .is_ok()
        );
        assert!(resolve(&base(false, &ONE, &[64], 0, 0xa000, true), &out).is_err());
        assert!(
            resolve(
                &base(true, &ONE, &[], NO_RASTERIZED_STREAM, FL11, true),
                &out
            )
            .is_err()
        );
        assert!(
            resolve(
                &base(false, &ONE, &[], NO_RASTERIZED_STREAM, FL11, false),
                &out
            )
            .is_err()
        );
        assert!(resolve(&base(false, &ONE, &[], 3, FL11, true), &out).is_ok());
        assert!(resolve(&base(false, &ONE, &[], 4, FL11, true), &out).is_err());
        assert!(resolve(&base(false, &ONE, &[], 1, 0xa000, true), &out).is_err());
        assert!(
            resolve(
                &base(false, &ONE, &[], NO_RASTERIZED_STREAM, 0xa000, true),
                &out
            )
            .is_err()
        );
    }
}
