//! Verifier tests on the sample `.vmset` format and `tests/fixtures/recipe/sample-set.toml`.

use super::*;

pub(crate) mod sample {
    use super::super::{MAGIC, Section, section_checksum};

    pub const RECIPE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/recipe/sample-set.toml"
    );
    pub const OWNER: &str = "XX0000TEST0";
    pub const SCHEMA_TEXT: &[u8] = b"brightness:u16;schedule:u16,u16;contrast:u16";
    pub const MODEL: u32 = 7;
    pub const DEFAULT_SAVE_TIME: u64 = 1_700_000_000;
    pub const DEFAULT_SCHEDULE_START: u16 = 20;
    pub const DEFAULT_SCHEDULE_END: u16 = 40;
    pub const DEFAULT_CONTRAST: u16 = 50;

    /// Section start offsets in the default sample layout.
    pub const HEADER_START: usize = 0x08;
    pub const SCHEMA_START: usize = 0x2e;
    pub const VALUES_START: usize = 0x6a;

    /// Field offsets relative to their section's first byte (the 8-byte name).
    pub const OWNER_OFFSET: usize = 0x15;
    pub const SAVE_TIME_OFFSET: usize = 12;
    pub const BRIGHTNESS_OFFSET: usize = 20;
    pub const SCHEDULE_START_OFFSET: usize = 22;
    pub const SCHEDULE_END_OFFSET: usize = 24;
    pub const RESERVED_OFFSET: usize = 28;
    pub const VALUES_CHECKSUM_OFFSET: usize = 76;

    pub struct Params<'a> {
        pub format_version: &'a str,
        pub model: u32,
        pub owner: &'a str,
        pub schema: &'a [u8],
        pub save_time: u64,
        pub brightness: u16,
        pub schedule_start: u16,
        pub schedule_end: u16,
        pub contrast: u16,
    }

    impl Default for Params<'static> {
        fn default() -> Self {
            Params {
                format_version: "1.0",
                model: MODEL,
                owner: OWNER,
                schema: SCHEMA_TEXT,
                save_time: DEFAULT_SAVE_TIME,
                brightness: 213,
                schedule_start: DEFAULT_SCHEDULE_START,
                schedule_end: DEFAULT_SCHEDULE_END,
                contrast: DEFAULT_CONTRAST,
            }
        }
    }

    fn fnv1a32(bytes: &[u8]) -> u32 {
        let mut h: u32 = 0x811c_9dc5;
        for &b in bytes {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
        h
    }

    pub fn push_section(out: &mut Vec<u8>, name: &str, payload: &[u8]) {
        assert!(name.len() <= 8);
        let start = out.len();
        let mut raw_name = [0u8; 8];
        raw_name[..name.len()].copy_from_slice(name.as_bytes());
        out.extend_from_slice(&raw_name);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        let ck = fnv1a32(&out[start..]);
        out.extend_from_slice(&ck.to_le_bytes());
    }

    pub fn build(p: &Params<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);

        let mut header = Vec::new();
        header.extend_from_slice(&(p.format_version.len() as u16).to_le_bytes());
        header.extend_from_slice(p.format_version.as_bytes());
        header.extend_from_slice(&p.model.to_le_bytes());
        header.extend_from_slice(&(p.owner.len() as u16).to_le_bytes());
        header.extend_from_slice(p.owner.as_bytes());
        push_section(&mut out, "HEADER", &header);

        push_section(&mut out, "SCHEMA", p.schema);

        let mut values = Vec::with_capacity(64);
        values.extend_from_slice(&p.save_time.to_le_bytes());
        values.extend_from_slice(&p.brightness.to_le_bytes());
        values.extend_from_slice(&p.schedule_start.to_le_bytes());
        values.extend_from_slice(&p.schedule_end.to_le_bytes());
        values.extend_from_slice(&p.contrast.to_le_bytes());
        for i in 0..48u8 {
            values.push(i + 1);
        }
        push_section(&mut out, "VALUES", &values);
        out
    }

    /// Build a sample `.vmset` with `brightness`; brightness 0 turns the schedule off.
    pub fn file(brightness: u16) -> Vec<u8> {
        let (schedule_start, schedule_end) = if brightness == 0 {
            (0, 0)
        } else {
            (DEFAULT_SCHEDULE_START, DEFAULT_SCHEDULE_END)
        };
        build(&Params {
            brightness,
            schedule_start,
            schedule_end,
            ..Params::default()
        })
    }

    pub fn original() -> Vec<u8> {
        file(213)
    }

    pub fn edited_214() -> Vec<u8> {
        file(214)
    }

    pub fn edited_0() -> Vec<u8> {
        file(0)
    }

    pub fn edited_65535() -> Vec<u8> {
        file(65535)
    }

    /// Recompute every section checksum in place.
    pub fn reseal(b: &mut [u8]) {
        let mut o = MAGIC.len();
        while o < b.len() {
            let plen = u32::from_le_bytes(b[o + 8..o + 12].try_into().unwrap()) as usize;
            let end = o + 12 + plen + 4;
            let s = Section {
                name: String::new(),
                start: o,
                end,
                payload: o + 12,
            };
            let ck = section_checksum(b, &s);
            b[end - 4..end].copy_from_slice(&ck.to_le_bytes());
            o = end;
        }
    }
}

/// The sample recipe's [[fingerprints]] and [fields.*], through the recipe parser.
fn recipe_map() -> FileMap {
    crate::recipe::Recipe::load(std::path::Path::new(sample::RECIPE))
        .expect("sample recipe")
        .map()
}

fn set_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

const BRIGHTNESS: usize = sample::VALUES_START + sample::BRIGHTNESS_OFFSET;

// ---- sections, checksum, fingerprint ----

#[test]
fn sections_and_checksums_of_the_sample_layout() {
    let b = sample::original();
    let s = sections(&b).unwrap();
    let names: Vec<_> = s
        .iter()
        .map(|s| (s.name.as_str(), s.start, s.end))
        .collect();
    assert_eq!(
        names,
        [
            ("HEADER", 0x08, 0x2e),
            ("SCHEMA", 0x2e, 0x6a),
            ("VALUES", 0x6a, 0xba),
        ]
    );
    for sec in &s {
        assert_eq!(section_checksum(&b, sec), u32_at(&b, sec.end - 4).unwrap());
    }
    // Official FNV-1a 32 vector for b"a": 0xe40c292c.
    let probe = Section {
        name: String::new(),
        start: 0,
        end: 5,
        payload: 0,
    };
    assert_eq!(section_checksum(b"a\0\0\0\0", &probe), 0xe40c_292c);
}

#[test]
fn truncated_and_corrupt_files_are_parse_errors() {
    let b = sample::original();
    assert_eq!(
        sections(&b[..b.len() / 3]).unwrap_err().kind(),
        "parse_error"
    );
    let mut c = b.clone();
    c[sample::VALUES_START + sample::RESERVED_OFFSET + 4] ^= 1; // payload bit without checksum
    assert!(matches!(sections(&c), Err(VerifyError::Parse(m)) if m.contains("checksum")));
    let mut c = b.clone();
    c[sample::HEADER_START + 8] = 0xff; // payload length beyond the file
    assert_eq!(sections(&c).unwrap_err().kind(), "parse_error");
    // Hostile u32 length near u32::MAX must never overflow.
    for len in [u32::MAX, u32::MAX - 3, u32::MAX - 15] {
        let mut c = b.clone();
        c[sample::HEADER_START + 8..sample::HEADER_START + 12].copy_from_slice(&len.to_le_bytes());
        assert_eq!(sections(&c).unwrap_err().kind(), "parse_error");
    }
    // Invalid section names (all-zero, non-alphanumeric, non-zero after padding).
    for bad_name in [b"\0\0\0\0\0\0\0\0", b"BAD_NAME", b"A\0B\0\0\0\0\0"] {
        let mut c = b.clone();
        c[sample::HEADER_START..sample::HEADER_START + 8].copy_from_slice(bad_name);
        sample::reseal(&mut c);
        assert_eq!(sections(&c).unwrap_err().kind(), "parse_error");
    }
    // Duplicate section name.
    let mut dup = MAGIC.to_vec();
    sample::push_section(&mut dup, "HEADER", b"x");
    sample::push_section(&mut dup, "HEADER", b"y");
    assert_eq!(sections(&dup).unwrap_err().kind(), "parse_error");
    // Magic only (no sections), empty input and junk.
    assert_eq!(sections(MAGIC).unwrap_err().kind(), "parse_error");
    let e = sections(b"").unwrap_err();
    assert_eq!(e.kind(), "parse_error");
    assert!(
        e.to_string()
            .starts_with("this is not a valid settings file:")
    );
    assert!(sections(&[0xff; 64]).is_err());
}

#[test]
fn random_and_mutated_input_never_panics() {
    let base = sample::original();
    let map = recipe_map();
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for i in 0..3000 {
        let mut b = if i % 3 == 0 {
            (0..(next() % 300) as usize)
                .map(|_| next() as u8)
                .collect::<Vec<_>>()
        } else {
            base.clone()
        };
        for _ in 0..(next() % 8) {
            if b.is_empty() {
                break;
            }
            let at = (next() as usize) % b.len();
            b[at] = next() as u8;
        }
        if i % 5 == 0 {
            b.truncate((next() as usize) % (b.len() + 1));
        }
        let _ = sections(&b);
        let _ = fingerprint(&b);
        let _ = verify(&map, "brightness", 214, &base, &base, b);
    }
}

#[test]
fn fingerprint_reads_format_model_schema_and_layout() {
    let fp = fingerprint(&sample::original()).unwrap();
    assert_eq!(fp.format_version, "1.0");
    assert_eq!(fp.model, 7);
    assert_eq!(fp.sections[2], "VALUES:0x6a-0xba");
    assert_eq!(fp.schema_sha256.len(), 64);
    assert_eq!(u16_at(&sample::original(), BRIGHTNESS), Some(213));
    assert_eq!(u16_at(&sample::edited_214(), BRIGHTNESS), Some(214));
}

#[test]
fn unknown_device_is_refused() {
    let map = recipe_map();
    let b = sample::original();
    // Modified schema hash in the recipe's fingerprint: refused.
    let mut bad_schema = map.clone();
    bad_schema.fingerprints[0].schema_sha256 = "f".repeat(64);
    assert_eq!(
        check_fingerprint(&bad_schema, &b).unwrap_err().kind(),
        "unknown_device"
    );
    let e = verify(&bad_schema, "brightness", 214, &b, &b, sample::edited_214()).unwrap_err();
    assert_eq!(e.kind(), "unknown_device");
    assert!(
        e.to_string()
            .contains("hasn't been checked for this kind of file")
    );
    // Same schema, other model: refused.
    let other_model = sample::build(&sample::Params {
        model: 8,
        ..sample::Params::default()
    });
    assert_eq!(
        check_fingerprint(&map, &other_model).unwrap_err().kind(),
        "unknown_device"
    );
    // Same model, different layout (longer VALUES section): refused.
    let mut longer = b.clone();
    longer.extend_from_slice(&[0, 0, 0, 0]);
    let new_plen = (68u32).to_le_bytes();
    longer[sample::VALUES_START + 8..sample::VALUES_START + 12].copy_from_slice(&new_plen);
    sample::reseal(&mut longer);
    assert!(sections(&longer).is_ok());
    assert_eq!(
        check_fingerprint(&map, &longer).unwrap_err().kind(),
        "unknown_device"
    );
    assert!(check_fingerprint(&map, &b).is_ok());
}

// ---- Rule 1 ----

#[test]
fn rule1_identical_control_passes() {
    let b = sample::original();
    assert_eq!(rule1(&b, &b.clone()), Ok(()));
}

#[test]
fn rule1_rewrite_on_close_fails_with_count() {
    let b = sample::original();
    let mut c = b.clone();
    let off = sample::VALUES_START + sample::SAVE_TIME_OFFSET;
    c[off] ^= 0x10; // a save timestamp refreshed on close
    sample::reseal(&mut c);
    let expected = b.iter().zip(&c).filter(|(x, y)| x != y).count();
    let e = rule1(&b, &c).unwrap_err();
    assert_eq!(e.kind(), "rule1_failed");
    assert!(
        matches!(
            e,
            VerifyError::OpenCloseChanged {
                bytes,
                first_offset
            } if bytes == expected && first_offset == off
        ),
        "{e:?}"
    );
    assert!(e.to_string().starts_with(&format!(
        "the app would change {expected} bytes of this file"
    )));
    let e = verify(
        &recipe_map(),
        "brightness",
        214,
        &b,
        &c,
        sample::edited_214(),
    )
    .unwrap_err();
    assert_eq!(e.kind(), "rule1_failed");
    assert!(rule1(&b, &b[..b.len() - 1]).is_err());
}

// ---- Rule 2 ----

#[test]
fn rule2_sample_edits_pass() {
    let map = recipe_map();
    let b = sample::original();
    let edited = sample::edited_214();
    let expected_changed = b.iter().zip(&edited).filter(|(x, y)| x != y).count();
    let v = verify(&map, "brightness", 214, &b, &b, edited.clone()).unwrap();
    let r = v.report();
    assert_eq!(
        (r.old, r.new, r.bytes_changed),
        (213, 214, expected_changed)
    );
    assert!((2..=5).contains(&r.bytes_changed));
    assert_eq!(
        r.dependents.len(),
        1,
        "only the checksum: {:?}",
        r.dependents
    );
    assert_eq!(r.dependents[0].name, "VALUES checksum");
    assert_eq!(v.bytes(), edited);
    assert_eq!(v.sha256(), sha256_hex(&edited));

    let r = rule2(&map, "brightness", 65535, &b, &sample::edited_65535()).unwrap();
    assert_eq!(r.new, 65535);
}

#[test]
fn rule2_zero_brightness_labels_the_schedule_dependents() {
    let map = recipe_map();
    let b = sample::original();
    let r = rule2(&map, "brightness", 0, &b, &sample::edited_0()).unwrap();
    let sched: Vec<_> = r
        .dependents
        .iter()
        .filter(|d| d.gui_label.as_deref() == Some("Use schedule"))
        .map(|d| (d.old, d.new))
        .collect();
    assert_eq!(sched, [(20, 0), (40, 0)]);
}

#[test]
fn rule2_stray_byte_fails() {
    let map = recipe_map();
    let b = sample::original();
    let mut e = sample::edited_214();
    e[sample::VALUES_START + sample::RESERVED_OFFSET + 10] ^= 0x01;
    sample::reseal(&mut e);
    let err = rule2(&map, "brightness", 214, &b, &e).unwrap_err();
    assert!(
        matches!(
            err,
            VerifyError::StrayChange {
                section_offset: 38,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(
        err.to_string()
            .contains("the app changed more than expected")
    );
    // Other sections are covered too: a HEADER byte outside format/model (owner tag)...
    let mut e = sample::edited_214();
    e[sample::HEADER_START + sample::OWNER_OFFSET + 2] ^= 0x02;
    sample::reseal(&mut e);
    let err = rule2(&map, "brightness", 214, &b, &e).unwrap_err();
    assert!(
        matches!(
            &err,
            VerifyError::StrayChange { section, section_offset: 0x17, .. } if section == "HEADER"
        ),
        "{err:?}"
    );
    // ...and any SCHEMA byte, which changes the schema hash itself.
    let mut e = sample::edited_214();
    e[sample::SCHEMA_START + 12] ^= 0x80;
    sample::reseal(&mut e);
    assert_eq!(
        rule2(&map, "brightness", 214, &b, &e).unwrap_err().kind(),
        "unknown_device"
    );
}

#[test]
fn rule2_wrong_dependent_value_fails() {
    let map = recipe_map();
    let b = sample::original();
    // Schedule start zeroed although brightness is 214, not 0.
    let mut e = sample::edited_214();
    set_u16(
        &mut e,
        sample::VALUES_START + sample::SCHEDULE_START_OFFSET,
        0,
    );
    sample::reseal(&mut e);
    let err = rule2(&map, "brightness", 214, &b, &e).unwrap_err();
    assert!(
        matches!(
            &err,
            VerifyError::DependentMismatch { name, expected: 20, found: 0 }
                if name == "Schedule start"
        ),
        "{err:?}"
    );
    // Brightness 0 but schedule end left on.
    let mut e = sample::edited_0();
    set_u16(
        &mut e,
        sample::VALUES_START + sample::SCHEDULE_END_OFFSET,
        40,
    );
    sample::reseal(&mut e);
    assert_eq!(
        rule2(&map, "brightness", 0, &b, &e).unwrap_err().kind(),
        "rule2_failed"
    );
    // A wrong checksum never passes.
    let mut e = sample::edited_214();
    e[sample::VALUES_START + sample::VALUES_CHECKSUM_OFFSET] ^= 1;
    assert!(rule2(&map, "brightness", 214, &b, &e).is_err());
}

#[test]
fn rule2_target_must_hold_the_requested_value() {
    let map = recipe_map();
    let b = sample::original();
    let err = rule2(&map, "brightness", 215, &b, &sample::edited_214()).unwrap_err();
    assert_eq!(
        err,
        VerifyError::TargetMismatch {
            field: "brightness".into(),
            expected: 215,
            found: 214
        }
    );
    // No edit at all (the control) fails as well.
    assert!(rule2(&map, "brightness", 214, &b, &b).is_err());
}

#[test]
fn rule2_bit_masks_cover_packed_flags() {
    // A packed-flag field: low nibble of one reserved byte; neighbour bits belong to other settings.
    let mut map = recipe_map();
    let flags = Field {
        label: "Some flags".into(),
        ty: FieldType::U16,
        unit: String::new(),
        min: 0,
        max: 15,
        map: Location {
            section: "VALUES".into(),
            offset: 32,
            width: 1,
            mask: 0x0f,
        },
        dependents: vec![Dependent {
            name: "checksum".into(),
            gui_label: None,
            section: "VALUES".into(),
            offset: sample::VALUES_CHECKSUM_OFFSET as u32,
            width: 4,
            mask: 0xffff_ffff,
            relation: Relation::SectionChecksum,
        }],
    };
    map.fields.insert("flags".into(), flags);
    let b = sample::original();
    let at = sample::VALUES_START + 32;
    let mut ok = b.clone();
    ok[at] = (ok[at] & 0xf0) | 0x05;
    sample::reseal(&mut ok);
    assert_eq!(rule2(&map, "flags", 5, &b, &ok).unwrap().new, 5);
    let mut bad = ok.clone();
    bad[at] ^= 0x10; // a neighbouring setting's bit in the same byte
    sample::reseal(&mut bad);
    assert!(matches!(
        rule2(&map, "flags", 5, &b, &bad),
        Err(VerifyError::StrayChange { xor: 0x10, .. })
    ));
}

#[test]
fn values_outside_the_range_are_refused_before_anything_runs() {
    let map = recipe_map();
    let b = sample::original();
    for v in [-1, 65536, 70000] {
        let e = verify(&map, "brightness", v, &b, &b, b.clone()).unwrap_err();
        assert!(matches!(e, VerifyError::OutOfRange { .. }), "{v}: {e:?}");
    }
    assert_eq!(
        verify(&map, "nope", 1, &b, &b, b.clone())
            .unwrap_err()
            .kind(),
        "invalid_argument"
    );
}

// ---- recipe & independent decode agreement ----

#[test]
fn recipe_declares_the_sample_map() {
    let map = recipe_map();
    let f = &map.fields["brightness"];
    assert_eq!(
        (f.label.as_str(), f.ty, f.unit.as_str(), f.min, f.max),
        ("Brightness", FieldType::U16, "%", 0, 65535)
    );
    assert_eq!(
        f.map,
        Location {
            section: "VALUES".into(),
            offset: 20,
            width: 2,
            mask: 0xffff
        }
    );
    let rel: Vec<_> = f
        .dependents
        .iter()
        .map(|d| (d.offset, d.relation))
        .collect();
    assert_eq!(
        rel,
        [
            (76, Relation::SectionChecksum),
            (22, Relation::ZeroWhenTargetZero),
            (24, Relation::ZeroWhenTargetZero),
        ]
    );
    let fp = &map.fingerprints[0];
    assert_eq!((fp.format_version.as_str(), fp.model), ("1.0", 7));
    let actual = fingerprint(&sample::original()).unwrap();
    assert_eq!(actual.sections, fp.sections);
    assert_eq!(actual.schema_sha256, fp.schema_sha256);
}

#[test]
fn sample_recipe_map_agrees_with_independent_decode() {
    // Independently decode a `.vmset` container from raw bytes (without calling verify::sections
    // or verify::read_field) and check that the sample recipe's byte map reads identical values.
    struct Decoded {
        format_version: String,
        model: u32,
        owner: String,
        schema_section_sha256: String,
        brightness: u16,
        schedule_start: u16,
        schedule_end: u16,
        values_checksum: u32,
        sections: Vec<String>,
    }

    fn decode(b: &[u8]) -> Decoded {
        assert_eq!(&b[0..8], b"VMMSET\0\x01");
        let mut o = 8usize;
        let mut secs = Vec::new();
        let mut header = None;
        let mut schema_range = None;
        let mut values = None;
        while o < b.len() {
            let raw = &b[o..o + 8];
            let nlen = raw.iter().position(|&c| c == 0).unwrap_or(8);
            let name = std::str::from_utf8(&raw[..nlen]).unwrap().to_string();
            let plen = u32::from_le_bytes(b[o + 8..o + 12].try_into().unwrap()) as usize;
            let payload = &b[o + 12..o + 12 + plen];
            let end = o + 12 + plen + 4;
            let ck = u32::from_le_bytes(b[end - 4..end].try_into().unwrap());
            let mut h: u32 = 0x811c_9dc5;
            for &byte in &b[o..end - 4] {
                h ^= u32::from(byte);
                h = h.wrapping_mul(0x0100_0193);
            }
            assert_eq!(ck, h, "{name} checksum");
            secs.push(format!("{name}:{o:#x}-{end:#x}"));
            match name.as_str() {
                "HEADER" => header = Some(payload),
                "SCHEMA" => schema_range = Some(o..end),
                "VALUES" => values = Some((payload, ck)),
                _ => {}
            }
            o = end;
        }
        let hdr = header.expect("HEADER");
        let vlen = u16::from_le_bytes(hdr[0..2].try_into().unwrap()) as usize;
        let format_version = std::str::from_utf8(&hdr[2..2 + vlen]).unwrap().to_string();
        let model = u32::from_le_bytes(hdr[2 + vlen..6 + vlen].try_into().unwrap());
        let olen = u16::from_le_bytes(hdr[6 + vlen..8 + vlen].try_into().unwrap()) as usize;
        let owner = std::str::from_utf8(&hdr[8 + vlen..8 + vlen + olen])
            .unwrap()
            .to_string();
        let (val, values_checksum) = values.expect("VALUES");
        Decoded {
            format_version,
            model,
            owner,
            schema_section_sha256: sha256_hex(&b[schema_range.expect("SCHEMA")]),
            brightness: u16::from_le_bytes(val[8..10].try_into().unwrap()),
            schedule_start: u16::from_le_bytes(val[10..12].try_into().unwrap()),
            schedule_end: u16::from_le_bytes(val[12..14].try_into().unwrap()),
            values_checksum,
            sections: secs,
        }
    }

    let map = recipe_map();
    let f = &map.fields["brightness"];
    for (brightness, sched_start, sched_end) in [
        (213u16, 20u16, 40u16),
        (214, 20, 40),
        (65535, 20, 40),
        (0, 0, 0),
    ] {
        let b = sample::build(&sample::Params {
            brightness,
            schedule_start: sched_start,
            schedule_end: sched_end,
            ..sample::Params::default()
        });
        let dec = decode(&b);
        assert_eq!(
            read_field(&map, "brightness", &b),
            Ok(u64::from(dec.brightness))
        );
        assert_eq!(
            read_u16_len_ascii(&b, "HEADER", sample::OWNER_OFFSET as u32).as_deref(),
            Some(dec.owner.as_str())
        );

        let secs = sections(&b).unwrap();
        for d in &f.dependents {
            let (at, mask) = resolve(&secs, &d.location()).unwrap();
            let val = read_loc(&b, at, &mask);
            match d.name.as_str() {
                "VALUES checksum" => assert_eq!(val, u64::from(dec.values_checksum)),
                "Schedule start" => assert_eq!(val, u64::from(dec.schedule_start)),
                "Schedule end" => assert_eq!(val, u64::from(dec.schedule_end)),
                other => panic!("unexpected dependent {other}"),
            }
        }

        let fp = fingerprint(&b).unwrap();
        assert_eq!(fp.format_version, dec.format_version);
        assert_eq!(fp.model, dec.model);
        assert_eq!(fp.schema_sha256, dec.schema_section_sha256);
        assert_eq!(fp.sections, dec.sections);
    }

    // Edits move only bytes covered by the map's target and declared dependents.
    let orig = sample::original();
    let secs = sections(&orig).unwrap();
    let mut allowed = Vec::new();
    let (at, mask) = resolve(&secs, &f.map).unwrap();
    allowed.push(at..at + mask.len());
    for d in &f.dependents {
        let (at, mask) = resolve(&secs, &d.location()).unwrap();
        allowed.push(at..at + mask.len());
    }
    for edited in [sample::edited_214(), sample::edited_0()] {
        let changed: Vec<usize> = (0..orig.len()).filter(|&i| orig[i] != edited[i]).collect();
        assert!(!changed.is_empty());
        for i in changed {
            assert!(
                allowed.iter().any(|r| r.contains(&i)),
                "byte {i:#x} moved outside the sample map"
            );
        }
    }
}

// ---- egress ----

struct Tmp(PathBuf);
impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("vmmate-verify-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A run: original next to the user's files, a guest dir with the closes.
fn run(t: &Tmp) -> (Ingress, Vec<u8>, PathBuf) {
    let orig = t.0.join("sample.vmset");
    std::fs::write(&orig, sample::original()).unwrap();
    let guest = t.0.join("guest");
    std::fs::create_dir_all(&guest).unwrap();
    let edited = guest.join("sample.vmset");
    std::fs::write(&edited, sample::edited_214()).unwrap();
    (ingress(&orig).unwrap(), sample::original(), edited)
}

#[test]
fn egress_writes_the_verified_buffer_with_create_new() {
    let t = Tmp::new("egress");
    let (ing, control, guest) = run(&t);
    let buf = read_output(&guest).unwrap();
    let v = verify(&recipe_map(), "brightness", 214, &ing.bytes, &control, buf).unwrap();
    let dest = output_path(&ing.path, "20261014-120000");
    assert!(dest.ends_with("sample.vmmate-20261014-120000.vmset"));
    // output_path preserves other extensions and adds none when the original has none.
    assert_eq!(
        output_path(Path::new("/tmp/config.cfg"), "20261014-120000"),
        PathBuf::from("/tmp/config.vmmate-20261014-120000.cfg")
    );
    assert_eq!(
        output_path(Path::new("/tmp/plain"), "20261014-120000"),
        PathBuf::from("/tmp/plain.vmmate-20261014-120000")
    );
    let out = egress(&ing, &v, &dest).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), sample::edited_214());
    assert_eq!(out.sha256, sha256_hex(&sample::edited_214()));
    // Never overwrites, not even with the same bytes.
    assert_eq!(
        egress(&ing, &v, &dest).unwrap_err(),
        VerifyError::Exists(dest.clone())
    );
    // The original is untouched.
    assert_eq!(std::fs::read(&ing.path).unwrap(), sample::original());
}

#[test]
fn guest_file_swapped_after_the_read_changes_nothing_written() {
    let t = Tmp::new("swap");
    let (ing, control, guest) = run(&t);
    let buf = read_output(&guest).unwrap();
    // The sandbox replaces the file, then makes it a symlink to something else.
    std::fs::write(&guest, b"evil").unwrap();
    std::fs::remove_file(&guest).unwrap();
    std::os::unix::fs::symlink(&ing.path, &guest).unwrap();
    let v = verify(&recipe_map(), "brightness", 214, &ing.bytes, &control, buf).unwrap();
    let dest = t.0.join("out.vmset");
    egress(&ing, &v, &dest).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), sample::edited_214());
    // A symlinked guest file is never read in the first place.
    assert!(read_output(&guest).is_err());
}

#[test]
fn egress_refuses_a_symlink_destination() {
    let t = Tmp::new("dest-link");
    let (ing, control, guest) = run(&t);
    let v = verify(
        &recipe_map(),
        "brightness",
        214,
        &ing.bytes,
        &control,
        read_output(&guest).unwrap(),
    )
    .unwrap();
    let dest = t.0.join("link.vmset");
    std::os::unix::fs::symlink(t.0.join("elsewhere.vmset"), &dest).unwrap();
    assert!(egress(&ing, &v, &dest).is_err());
    assert!(!t.0.join("elsewhere.vmset").exists());
}

#[test]
fn original_modified_mid_run_blocks_egress() {
    let t = Tmp::new("stale");
    let (ing, control, guest) = run(&t);
    let v = verify(
        &recipe_map(),
        "brightness",
        214,
        &ing.bytes,
        &control,
        read_output(&guest).unwrap(),
    )
    .unwrap();
    std::fs::write(&ing.path, sample::edited_65535()).unwrap(); // the user saved meanwhile
    let dest = t.0.join("out.vmset");
    let e = egress(&ing, &v, &dest).unwrap_err();
    assert_eq!(e, VerifyError::StaleOriginal);
    assert!(
        e.to_string()
            .contains("your original changed during the run")
    );
    assert!(!dest.exists());
    // Deleted originals count as changed too.
    std::fs::remove_file(&ing.path).unwrap();
    assert_eq!(
        egress(&ing, &v, &dest).unwrap_err(),
        VerifyError::StaleOriginal
    );
}

// ---- session replace ----

fn verified(t: &Tmp) -> (Ingress, Verified) {
    let (ing, control, guest) = run(t);
    let v = verify(
        &recipe_map(),
        "brightness",
        214,
        &ing.bytes,
        &control,
        read_output(&guest).unwrap(),
    )
    .unwrap();
    (ing, v)
}

#[test]
fn session_file_is_replaced_atomically_only_with_the_sha_vmmate_wrote() {
    let t = Tmp::new("replace");
    let (ing, v) = verified(&t);
    let dest = t.0.join("sample.vmmate-20261014-120000.vmset");
    std::fs::write(&dest, sample::edited_65535()).unwrap();
    let wrote = sha256_hex(&sample::edited_65535());
    let out = egress_replace(&ing, &v, &dest, &wrote).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), sample::edited_214());
    assert_eq!(out.sha256, sha256_hex(&sample::edited_214()));
    // No temp file is left behind.
    let names: Vec<_> = std::fs::read_dir(&t.0)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.contains("vmmate-tmp")), "{names:?}");
    assert_eq!(std::fs::read(&ing.path).unwrap(), sample::original());
}

#[test]
fn an_externally_modified_session_file_is_refused() {
    let t = Tmp::new("replace-changed");
    let (ing, v) = verified(&t);
    let dest = t.0.join("session.vmset");
    std::fs::write(&dest, b"edited by hand").unwrap();
    let wrote = sha256_hex(&sample::edited_65535());
    let e = egress_replace(&ing, &v, &dest, &wrote).unwrap_err();
    assert_eq!(e, VerifyError::SessionChanged);
    assert_eq!(e.kind(), "session_changed");
    assert_eq!(std::fs::read(&dest).unwrap(), b"edited by hand");
    // A missing session file is refused too, and nothing is created.
    std::fs::remove_file(&dest).unwrap();
    assert_eq!(
        egress_replace(&ing, &v, &dest, &wrote).unwrap_err(),
        VerifyError::SessionChanged
    );
    assert!(!dest.exists());
}

#[test]
fn session_replace_rechecks_the_original_first() {
    let t = Tmp::new("replace-stale");
    let (ing, v) = verified(&t);
    let dest = t.0.join("session.vmset");
    std::fs::write(&dest, sample::edited_65535()).unwrap();
    std::fs::write(&ing.path, sample::edited_0()).unwrap();
    let wrote = sha256_hex(&sample::edited_65535());
    assert_eq!(
        egress_replace(&ing, &v, &dest, &wrote).unwrap_err(),
        VerifyError::StaleOriginal
    );
    assert_eq!(std::fs::read(&dest).unwrap(), sample::edited_65535());
}

#[test]
fn values_and_private_strings_read_through_the_map() {
    let map = recipe_map();
    assert_eq!(read_field(&map, "brightness", &sample::original()), Ok(213));
    assert_eq!(read_field(&map, "brightness", &sample::edited_0()), Ok(0));
    assert_eq!(
        read_field(&map, "nope", &sample::original()),
        Err(VerifyError::UnknownField("nope".into()))
    );
    assert_eq!(
        read_u16_len_ascii(&sample::original(), "HEADER", sample::OWNER_OFFSET as u32).as_deref(),
        Some(sample::OWNER)
    );
    assert_eq!(
        read_u16_len_ascii(b"junk", "HEADER", sample::OWNER_OFFSET as u32),
        None
    );
    assert!(check_value(&map, "brightness", 65_535).is_ok());
    assert!(matches!(
        check_value(&map, "brightness", 65_536),
        Err(VerifyError::OutOfRange { .. })
    ));
}
