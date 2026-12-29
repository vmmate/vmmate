// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/tests/metadata.c
//   Copyright 2011 Vincent Povirk for CodeWeavers
//   Copyright 2012,2017 Dmitry Timoshkov
//! Metadata readers (meta): Wine's own IFD and App1 test data (dlls/windowscodecs/tests/
//! metadata.c, IFD_data and app1_data) in both byte orders, the nested Exif/GPS/Interop
//! readers, chain and offset failures, limits, and XMP packets.

use std::sync::Arc;

use vmmate_wic::meta::{self, Error, Format, Item, Reader, Value};

struct W {
    b: Vec<u8>,
    le: bool,
}

impl W {
    fn u16(&mut self, v: u16) {
        self.b.extend(if self.le {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        });
    }
    fn u32(&mut self, v: u32) {
        self.b.extend(if self.le {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        });
    }
    fn u64(&mut self, v: u64) {
        self.b.extend(if self.le {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        });
    }
    /// An entry whose 4 value bytes are given as Wine's test writes them (a LE LONG) and swapped
    /// as its byte_swap_ifd_data swaps them for the big-endian copy.
    fn entry(&mut self, id: u16, ty: u16, count: u32, value: u32) {
        self.u16(id);
        self.u16(ty);
        self.u32(count);
        match ty {
            1 | 2 | 6 | 7 if count <= 4 => self.b.extend(value.to_le_bytes()),
            3 | 8 if count <= 2 => {
                let b = value.to_le_bytes();
                self.u16(u16::from_le_bytes([b[0], b[1]]));
                self.u16(u16::from_le_bytes([b[2], b[3]]));
            }
            _ => self.u32(value),
        }
    }
}

const XRES: u32 = 486;
const DOUBLE: u32 = 494;
const SRATIONAL: u32 = 502;
const STRING: u32 = 510;
const SHORTS: u32 = 524;
const LONGS: u32 = 532;
const FLOATS: u32 = 540;
const RATIONALS: u32 = 548;
const ABCD: u32 = u32::from_le_bytes(*b"abcd");

/// Wine's IFD_data (pack 2): 28 entries in a 40-entry array, then its values.
fn ifd_data(le: bool) -> Vec<u8> {
    let mut w = W { b: Vec::new(), le };
    w.u16(28);
    for (id, ty, count, value) in [
        (0xfe, 3, 1, 1),
        (0x100, 4, 1, 222),
        (0x101, 4, 1, 333),
        (0x102, 3, 1, 24),
        (0x103, 4, 1, 32773),
        (0x11a, 5, 1, XRES),
        (0xf001, 1, 1, 0x1122_3344),
        (0xf002, 1, 4, 0x1122_3344),
        (0xf003, 6, 1, 0x1122_3344),
        (0xf004, 8, 1, 0x1122_3344),
        (0xf005, 8, 2, 0x1122_3344),
        (0xf006, 9, 1, 0x1122_3344),
        (0xf007, 11, 1, 0x1122_3344),
        (0xf008, 12, 1, DOUBLE),
        (0xf009, 10, 1, SRATIONAL),
        (0xf00a, 1, 13, STRING),
        (0xf00b, 8, 4, SHORTS),
        (0xf00c, 9, 2, LONGS),
        (0xf00d, 11, 2, FLOATS),
        (0xf00e, 2, 13, STRING),
        (0xf00f, 2, 4, ABCD),
        (0xf010, 7, 13, STRING),
        (0xf011, 7, 4, ABCD),
        (0xf012, 1, 0, 0x1122_3344),
        (0xf013, 3, 0, 0x1122_3344),
        (0xf014, 4, 0, 0x1122_3344),
        (0xf015, 11, 0, 0x1122_3344),
        (0xf016, 10, 3, RATIONALS),
    ] {
        w.entry(id, ty, count, value);
    }
    w.b.resize(2 + 40 * 12, 0);
    w.u32(0);
    assert_eq!(w.b.len(), XRES as usize);
    w.u32(900);
    w.u32(3);
    w.u64(1_234_567_890.098_765_4_f64.to_bits());
    w.u32(0x1a2b_3c4d);
    w.u32(0x5a6b_7c8d);
    w.b.extend(b"Hello World!\0\0");
    for v in [0x0101, 0x0202, 0x0303, 0x0404] {
        w.u16(v);
    }
    w.u32(0x1122_3344);
    w.u32(0x5566_7788);
    w.u32(1234.5678f32.to_bits());
    w.u32(8_765.432f32.to_bits());
    for v in [
        0x0102_0304,
        0x0506_0708,
        0x1020_3040,
        0x5060_7080,
        0x1122_3344,
        0x5566_7788,
    ] {
        w.u32(v);
    }
    assert_eq!(w.b.len(), 572);
    w.b
}

fn hello() -> Vec<u8> {
    b"Hello World!\0".to_vec()
}

/// test_ifd_content's table.
fn expected() -> Vec<(u16, Value)> {
    use Value::*;
    let r4 = f32::from_bits;
    vec![
        (0xfe, U2(1)),
        (0x100, U4(222)),
        (0x101, U4(333)),
        (0x102, U2(24)),
        (0x103, U4(32773)),
        (0x11a, U8((3 << 32) | 900)),
        (0xf001, U1(0x44)),
        (0xf002, Vector(vec![U1(0x44), U1(0x33), U1(0x22), U1(0x11)])),
        (0xf003, I1(0x44)),
        (0xf004, I2(0x3344)),
        (0xf005, Vector(vec![I2(0x3344), I2(0x1122)])),
        (0xf006, I4(0x1122_3344)),
        (0xf007, R4(r4(0x1122_3344))),
        (
            0xf008,
            R8(f64::from_bits((0x41d2_6580 << 32) | 0xb486_522c)),
        ),
        (0xf009, I8((0x5a6b_7c8d << 32) | 0x1a2b_3c4d)),
        (0xf00a, Vector(hello().into_iter().map(U1).collect())),
        (
            0xf00b,
            Vector(vec![I2(0x0101), I2(0x0202), I2(0x0303), I2(0x0404)]),
        ),
        (0xf00c, Vector(vec![I4(0x1122_3344), I4(0x5566_7788)])),
        (
            0xf00d,
            Vector(vec![R4(r4(0x449a_522b)), R4(r4(0x4608_f5ba))]),
        ),
        (0xf00e, Str("Hello World!".into())),
        (0xf00f, Str("abcd".into())),
        (0xf010, Blob(hello())),
        (0xf011, Blob(b"abcd".to_vec())),
        (0xf012, U1(0x44)),
        (0xf013, U2(0x3344)),
        (0xf014, U4(0x1122_3344)),
        (0xf015, R4(r4(0x1122_3344))),
        (
            0xf016,
            Vector(vec![
                I8((0x0506_0708 << 32) | 0x0102_0304),
                I8((0x5060_7080 << 32) | 0x1020_3040),
                I8((0x5566_7788 << 32) | 0x1122_3344),
            ]),
        ),
    ]
}

fn check(r: &Reader, format: Format) {
    assert_eq!(r.format, format);
    let exp = expected();
    assert_eq!(r.items.len(), exp.len());
    for (item, (id, value)) in r.items.iter().zip(exp) {
        assert_eq!(item.schema, Value::Empty);
        assert_eq!(item.id, Value::U2(id));
        assert_eq!(item.value, value, "tag {id:#x}");
    }
}

#[test]
fn wine_ifd_data_both_byte_orders() {
    for format in [Format::Ifd, Format::Exif, Format::Gps, Format::Interop] {
        check(&meta::read(format, &ifd_data(true), true).unwrap(), format);
        check(
            &meta::read(format, &ifd_data(false), false).unwrap(),
            format,
        );
    }
}

/// Wine's app1_data: IFD0 with width, height and the Exif and GPS pointers.
fn app1_data(le: bool, interop: bool) -> Vec<u8> {
    let mut w = W {
        b: b"Exif\0\0".to_vec(),
        le,
    };
    w.b.extend(if le { b"II" } else { b"MM" });
    w.u16(0x2a);
    w.u32(8);
    let exif = 8 + 2 + 4 * 12 + 4;
    let gps = exif + 2 + 2 * 12 + 4;
    let interop_at = gps + 2 + 12 + 4;
    w.u16(4);
    w.entry(0x100, 4, 1, 222);
    w.entry(0x101, 4, 1, 333);
    w.entry(0x8769, 4, 1, exif);
    w.entry(0x8825, 4, 1, gps);
    w.u32(0);
    w.u16(2);
    w.entry(0x200, 3, 1, 444);
    w.entry(0xa005, 4, 1, if interop { interop_at } else { 7 });
    w.u32(0);
    w.u16(1);
    w.entry(0x300, 3, 1, 555);
    w.u32(0);
    w.u16(1);
    w.entry(0x1, 2, 4, u32::from_le_bytes(*b"R98\0"));
    w.u32(0);
    w.b
}

fn item(id: u16, value: Value) -> Item {
    Item {
        schema: Value::Empty,
        id: Value::U2(id),
        value,
    }
}

fn reader(format: Format, items: Vec<Item>) -> Value {
    Value::Reader(Arc::new(Reader { format, items }))
}

#[test]
fn app1_nests_ifd_exif_gps_interop() {
    for le in [true, false] {
        let r = meta::read(Format::App1, &app1_data(le, true), !le).unwrap();
        let interop = reader(Format::Interop, vec![item(1, Value::Str("R98".into()))]);
        let exif = reader(
            Format::Exif,
            vec![item(0x200, Value::U2(444)), item(0xa005, interop)],
        );
        let gps = reader(Format::Gps, vec![item(0x300, Value::U2(555))]);
        let ifd = reader(
            Format::Ifd,
            vec![
                item(0x100, Value::U4(222)),
                item(0x101, Value::U4(333)),
                item(0x8769, exif),
                item(0x8825, gps),
            ],
        );
        assert_eq!(
            r,
            Reader {
                format: Format::App1,
                items: vec![item(0, ifd)],
            }
        );
    }
    let b = app1_data(true, true);
    let r = meta::read_at(Format::Ifd, &b[6..], 8, true).unwrap();
    assert!(matches!(r.items[2].value, Value::Reader(_)));
    let r = meta::read_at(Format::Exif, &b[6..], 8, true).unwrap();
    assert_eq!(r.items[2].value, Value::U4(8 + 2 + 48 + 4));
    assert!(meta::read(Format::App1, &app1_data(true, false), true).is_err());
}

#[test]
fn app1_header_checks() {
    let good = app1_data(true, true);
    for (i, v) in [(0, b'e'), (5, 1), (6, b'X'), (7, b'M'), (8, 0x2b)] {
        let mut b = good.clone();
        b[i] = v;
        assert_eq!(
            meta::read(Format::App1, &b, true),
            Err(Error::Corrupt),
            "byte {i}"
        );
    }
    assert_eq!(
        meta::read(Format::App1, &good[..13], true),
        Err(Error::Corrupt)
    );
}

#[test]
fn chain_and_offsets_fail_as_wine() {
    let ifd = |next: u32| {
        let mut w = W {
            b: Vec::new(),
            le: true,
        };
        w.u16(1);
        w.entry(0x100, 3, 1, 5);
        w.u32(next);
        w
    };
    assert!(meta::read(Format::Ifd, &ifd(0).b, true).is_ok());
    let mut two = ifd(18);
    two.u16(0);
    two.u32(0);
    assert_eq!(
        meta::read(Format::Ifd, &two.b, true).unwrap().items.len(),
        1
    );
    let mut ring = ifd(18);
    ring.u16(0);
    ring.u32(18);
    assert_eq!(meta::read(Format::Ifd, &ring.b, true), Err(Error::Corrupt));
    assert_eq!(
        meta::read(Format::Ifd, &ifd(100).b, true),
        Err(Error::Corrupt)
    );
    assert_eq!(
        meta::read(Format::Ifd, &ifd(0).b[..16], true),
        Err(Error::Corrupt)
    );
    assert_eq!(meta::read(Format::Ifd, &[1, 0], true), Err(Error::Corrupt));
    assert_eq!(meta::read(Format::Ifd, &[0, 0], true), Err(Error::Corrupt));
    let mut out = W {
        b: Vec::new(),
        le: true,
    };
    out.u16(1);
    out.entry(0x10f, 2, 20, 1000);
    out.u32(0);
    assert_eq!(meta::read(Format::Ifd, &out.b, true), Err(Error::Corrupt));
    let mut huge = W {
        b: Vec::new(),
        le: true,
    };
    huge.u16(1);
    huge.entry(0x111, 4, 0x8000_0001, 0);
    huge.u32(0);
    assert_eq!(meta::read(Format::Ifd, &huge.b, true), Err(Error::Corrupt));
    let mut bad_ptr = W {
        b: Vec::new(),
        le: true,
    };
    bad_ptr.u16(1);
    bad_ptr.entry(0x8769, 4, 1, 0xffff);
    bad_ptr.u32(0);
    assert_eq!(
        meta::read(Format::Ifd, &bad_ptr.b, true),
        Err(Error::Corrupt)
    );
    assert!(meta::read(Format::Exif, &bad_ptr.b, true).is_ok());
}

#[test]
fn unknown_types_and_pointers_of_other_types() {
    let mut w = W {
        b: Vec::new(),
        le: true,
    };
    w.u16(4);
    w.entry(0x1, 0, 1, 5);
    w.entry(0x2, 13, 1, 5);
    w.entry(0x3, 0x4242, 9, 5);
    w.entry(0x8769, 3, 1, 5);
    w.u32(0);
    let r = meta::read(Format::Ifd, &w.b, true).unwrap();
    let v: Vec<_> = r.items.iter().map(|i| i.value.clone()).collect();
    assert_eq!(
        v,
        [
            Value::Empty,
            Value::Blob(vec![]),
            Value::Blob(vec![]),
            Value::U2(5)
        ]
    );
}

#[test]
fn limits_many_entries_at_one_large_range() {
    let mut w = W {
        b: Vec::new(),
        le: true,
    };
    let n = 200u16;
    w.u16(n);
    let data = 2 + 12 * u32::from(n) + 4;
    for i in 0..n {
        w.entry(i, 7, 1 << 20, data);
    }
    w.u32(0);
    w.b.resize(data as usize + (1 << 20), 0x5a);
    assert_eq!(meta::read(Format::Ifd, &w.b, true), Err(Error::TooBig));
    let mut w2 = W {
        b: Vec::new(),
        le: true,
    };
    w2.u16(n);
    for i in 0..n {
        w2.entry(i, 1, 1 << 16, data);
    }
    w2.u32(0);
    w2.b.resize(data as usize + (1 << 16), 1);
    assert_eq!(meta::read(Format::Ifd, &w2.b, true), Err(Error::TooBig));
}

#[test]
fn unknown_reader_is_one_blob() {
    let r = meta::read(Format::Unknown, b"lalala", true).unwrap();
    assert_eq!(
        r,
        Reader {
            format: Format::Unknown,
            items: vec![Item {
                schema: Value::Empty,
                id: Value::Empty,
                value: Value::Blob(b"lalala".to_vec())
            }]
        }
    );
    assert_eq!(
        meta::read(Format::XmpSeq, b"", true),
        Err(Error::Unsupported)
    );
}

const DC: &str = "http://purl.org/dc/elements/1.1/";
const XAP: &str = "http://ns.adobe.com/xap/1.0/";

fn w(s: &str) -> Value {
    Value::WStr(s.into())
}

fn prop(ns: &str, id: &str, value: Value) -> Item {
    Item {
        schema: w(ns),
        id: w(id),
        value,
    }
}

fn li(i: u32, value: Value) -> Item {
    Item {
        schema: Value::Empty,
        id: Value::U4(i),
        value,
    }
}

#[test]
fn xmp_packet() {
    let x = r#"<?xpacket begin="﻿" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="Test">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <!-- a comment -->
  <rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmp:CreatorTool="Tool &amp; Co &#x263A;" xmp:Rating='4'>
   <xmp:CreateDate>2026-11-04T10:00:00</xmp:CreateDate>
  </rdf:Description>
  <rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/">
   <dc:creator><rdf:Seq><rdf:li>A</rdf:li><rdf:li>B &lt;b&gt;</rdf:li></rdf:Seq></dc:creator>
   <dc:subject><rdf:Bag><rdf:li>x</rdf:li></rdf:Bag></dc:subject>
   <dc:title><rdf:Alt><rdf:li xml:lang="x-default"><![CDATA[T<1>]]></rdf:li></rdf:Alt></dc:title>
   <dc:source rdf:resource="http://example.com/"/>
   <dc:relation rdf:parseType="Resource"><dc:type>t</dc:type></dc:relation>
   <dc:coverage><rdf:Description dc:format="f"/></dc:coverage>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    let expect = Reader {
        format: Format::Xmp,
        items: vec![
            prop(XAP, "CreatorTool", w("Tool & Co ☺")),
            prop(XAP, "Rating", w("4")),
            prop(XAP, "CreateDate", w("2026-11-04T10:00:00")),
            prop(
                DC,
                "creator",
                reader(Format::XmpSeq, vec![li(0, w("A")), li(1, w("B <b>"))]),
            ),
            prop(DC, "subject", reader(Format::XmpBag, vec![li(0, w("x"))])),
            prop(DC, "title", reader(Format::XmpAlt, vec![li(0, w("T<1>"))])),
            prop(DC, "source", w("http://example.com/")),
            prop(
                DC,
                "relation",
                reader(Format::XmpStruct, vec![prop(DC, "type", w("t"))]),
            ),
            prop(
                DC,
                "coverage",
                reader(Format::XmpStruct, vec![prop(DC, "format", w("f"))]),
            ),
        ],
    };
    assert_eq!(meta::read(Format::Xmp, x.as_bytes(), true).unwrap(), expect);
    let mut app1 = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    app1.extend(x.as_bytes());
    assert_eq!(meta::read(Format::Xmp, &app1, true).unwrap(), expect);
}

#[test]
fn xmp_rejects_malformed_and_dtds() {
    let ns = r#"xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#""#;
    for (x, e) in [
        ("", Error::Corrupt),
        ("<a>", Error::Corrupt),
        ("<a></b>", Error::Corrupt),
        ("<a b=c/>", Error::Corrupt),
        ("<a>&foo;</a>", Error::Corrupt),
        ("<a>&#0;</a>", Error::Corrupt),
        ("<p:a/>", Error::Corrupt),
        (
            "<!DOCTYPE a [<!ENTITY e \"x\">]><a>&e;</a>",
            Error::Unsupported,
        ),
        ("<a><!-- x</a>", Error::Corrupt),
    ] {
        assert_eq!(meta::read(Format::Xmp, x.as_bytes(), true), Err(e), "{x}");
    }
    assert_eq!(
        meta::read(Format::Xmp, b"\xff\xfe<\0a\0/\0>\0", true),
        Err(Error::Unsupported)
    );
    let deep = format!("<r {ns}>{}{}</r>", "<a>".repeat(100), "</a>".repeat(100));
    assert_eq!(
        meta::read(Format::Xmp, deep.as_bytes(), true),
        Err(Error::Corrupt)
    );
    let ok = format!("<rdf:RDF {ns}><rdf:Description/></rdf:RDF>");
    assert_eq!(
        meta::read(Format::Xmp, ok.as_bytes(), true).unwrap().items,
        vec![]
    );
    let big = format!(
        "<rdf:RDF {ns} xmlns:p=\"u\"><rdf:Description>{}</rdf:Description></rdf:RDF>",
        "<p:a>xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx</p:a>".repeat(400_000)
    );
    assert_eq!(
        meta::read(Format::Xmp, big.as_bytes(), true),
        Err(Error::TooBig)
    );
}

#[test]
fn failures_carry_wines_error_class() {
    let fail = |f: Format, b: &[u8], at: usize| meta::read_at_ex(f, b, at, true).unwrap_err();
    let mut ring = W {
        b: Vec::new(),
        le: true,
    };
    ring.u16(0);
    ring.u32(6);
    ring.u16(0);
    ring.u32(6);
    assert_eq!(
        fail(Format::Ifd, &ring.b, 0),
        meta::Failure {
            error: Error::Corrupt,
            bad_header: true
        }
    );
    assert!(!fail(Format::Ifd, &[1], 0).bad_header);
    assert!(!fail(Format::Ifd, &ifd_data(true), 600).bad_header);
    let mut out = W {
        b: Vec::new(),
        le: true,
    };
    out.u16(1);
    out.entry(0x10f, 2, 20, 1000);
    out.u32(0);
    assert!(!fail(Format::Ifd, &out.b, 0).bad_header);
    let mut b = app1_data(true, true);
    b[0] = b'e';
    assert!(fail(Format::App1, &b, 0).bad_header);
    assert!(fail(Format::App1, b"Exif", 0).bad_header);
    let b = app1_data(true, false);
    assert!(!fail(Format::App1, &b, 0).bad_header);
    assert!(fail(Format::Xmp, b"<a>", 0).bad_header);
    assert_eq!(
        meta::read_at(Format::Ifd, &ifd_data(true), 0, true).map(|r| r.items.len()),
        Ok(28)
    );
}

#[test]
fn jpeg_blocks_walk_like_wine() {
    let seg = |m: u8, p: &[u8]| {
        let mut v = vec![0xff, m];
        v.extend(((p.len() + 2) as u16).to_be_bytes());
        v.extend(p);
        v
    };
    let exif = app1_data(true, true);
    let mut xmp = b"http://ns.adobe.com/xap/1.0/".to_vec();
    xmp.push(0);
    xmp.extend(b"<x/>");
    let mut j = vec![0xff, 0xd8];
    j.extend(seg(0xe0, b"JFIF"));
    let e = j.len() + 4;
    j.extend(seg(0xe1, &exif));
    let x = j.len() + 4 + 29;
    j.extend(seg(0xe1, &xmp));
    j.extend(seg(0xe1, b"other"));
    j.extend(seg(0xdb, &[0; 65]));
    j.extend(seg(0xda, &[0; 10]));
    j.extend(seg(0xe1, &exif));
    let blocks = meta::jpeg_blocks(&j);
    assert_eq!(
        blocks,
        vec![(Format::App1, e..e + exif.len()), (Format::Xmp, x..x + 4)]
    );
    assert!(meta::read(Format::App1, &j[blocks[0].1.clone()], true).is_ok());
    let mut t = j[..e + 10].to_vec();
    assert_eq!(meta::jpeg_blocks(&t), vec![(Format::App1, e..e + 10)]);
    t.truncate(3);
    assert!(meta::jpeg_blocks(&t).is_empty());
    assert!(meta::jpeg_blocks(&[0xff, 0xd8, 0xff, 0xe1, 0, 0, 0, 0]).is_empty());
}

/// IFD0 with 65535 Exif pointers at one Exif IFD whose chain check walks 4096 IFDs:
/// the Exif IFD is read once and shared (read per entry, the per-IFD cost would make it TooBig).
#[test]
fn nested_ifds_are_read_once_per_offset() {
    let mut w = W {
        b: Vec::new(),
        le: true,
    };
    let n = u16::MAX;
    w.u16(n);
    let exif = 2 + 12 * u32::from(n) + 4;
    for _ in 0..n {
        w.entry(0x8769, 4, 1, exif);
    }
    w.u32(0);
    w.u16(1);
    w.entry(0x9000, 7, 4, u32::from_le_bytes(*b"0220"));
    let mut next = exif + 2 + 12 + 4;
    w.u32(next);
    for k in 0..4095 {
        w.u16(0);
        next += 6;
        w.u32(if k == 4094 { 0 } else { next });
    }
    let r = meta::read(Format::Ifd, &w.b, true).unwrap();
    assert_eq!(r.items.len(), usize::from(n));
    let Value::Reader(first) = &r.items[0].value else {
        panic!("not nested: {:?}", r.items[0].value);
    };
    assert_eq!(first.format, Format::Exif);
    assert_eq!(first.items.len(), 1);
    for i in &r.items {
        assert!(matches!(&i.value, Value::Reader(x) if Arc::ptr_eq(first, x)));
    }
}

/// 65535 Exif pointers at distinct empty IFDs chained in runs of 4096: every IFD a read
/// visits is charged, so the walks end in TooBig instead of 134M free links.
#[test]
fn empty_ifds_are_charged() {
    let mut w = W {
        b: Vec::new(),
        le: true,
    };
    let n = u16::MAX;
    w.u16(n);
    let base = 2 + 12 * u32::from(n) + 4;
    for i in 0..u32::from(n) {
        w.entry(0x8769, 4, 1, base + 6 * i);
    }
    w.u32(0);
    for i in 0..u32::from(n) {
        w.u16(0);
        w.u32(if (i + 1) % 4096 == 0 || i + 1 == u32::from(n) {
            0
        } else {
            base + 6 * (i + 1)
        });
    }
    assert_eq!(meta::read(Format::Ifd, &w.b, true), Err(Error::TooBig));
}
