// The ndr fuzz body: the NDR 2.0 reader on arbitrary stub data, driven by a small program
// of reads (scalars, GUIDs, context handles, pointers, conformant varying strings,
// conformant arrays, alignment, raw bytes), then the writer's encoding of values taken
// from the input read back by the reader. Input: one length byte L, L program bytes, the
// stub. Checked: every read stays inside the stub and consumes at least what it returns,
// a failed read never moves past the end, and what the writer encodes reads back
// unchanged. The fuzz target also caps the largest single allocation per input (a length
// from the wire must never be allocated before it is checked). Returns how many reads
// succeeded.

use vmmate_svchost::ndr::{Ctx, Reader, Writer, eq_icase};

pub fn run(data: &[u8]) -> usize {
    let Some((&plen, rest)) = data.split_first() else {
        return 0;
    };
    let plen = (plen as usize).min(rest.len());
    let (prog, stub) = rest.split_at(plen);
    let mut r = Reader::new(stub);
    let mut ok = 0;
    let mut strings: Vec<Vec<u16>> = Vec::new();
    for &op in prog {
        let before = r.remaining();
        let consumed = |r: &Reader| before - r.remaining();
        let good = match op % 12 {
            0 => r.u16().is_ok(),
            1 => r.u32().is_ok(),
            2 => r.u64().is_ok(),
            3 => r.guid().is_ok(),
            4 => r.ctx().is_ok(),
            5 => r.ptr().is_ok(),
            6 | 7 => {
                let s = if op % 12 == 6 {
                    r.wstr().map(Some)
                } else {
                    r.unique_wstr()
                };
                match s {
                    Ok(Some(s)) => {
                        assert!(
                            2 * s.len() + 2 + 12 <= consumed(&r),
                            "string larger than its bytes"
                        );
                        strings.push(s);
                        true
                    }
                    Ok(None) => true,
                    Err(_) => false,
                }
            }
            8 => match r.conformant_bytes() {
                Ok(b) => {
                    assert!(b.len() + 4 <= consumed(&r));
                    true
                }
                Err(_) => false,
            },
            9 => r.align(1 << (op >> 4 & 3)).is_ok(),
            10 => r.bytes((op >> 4) as usize).is_ok(),
            _ => {
                if let [a, b, ..] = strings.as_slice() {
                    assert_eq!(eq_icase(a, b), eq_icase(b, a), "eq_icase is symmetric");
                    assert!(eq_icase(a, a));
                }
                true
            }
        };
        assert!(r.remaining() <= before, "a read moved backwards");
        assert!(r.remaining() <= stub.len());
        if good {
            ok += 1;
        }
    }
    round_trip(prog, stub);
    ok
}

/// Values from the input through the writer and back through the reader, in program order.
fn round_trip(prog: &[u8], stub: &[u8]) {
    let mut src = Src::new(stub);
    let mut wr = Writer::new();
    enum V {
        U32(u32),
        U64(u64),
        Guid([u8; 16]),
        Ctx(Ctx),
        Ptr(bool),
        Str(Vec<u16>),
        Bytes(Vec<u8>),
    }
    let mut vals = Vec::new();
    for &op in prog.iter().take(64) {
        let v = match op % 7 {
            0 => V::U32(src.u32()),
            1 => V::U64(u64::from(src.u32()) << 32 | u64::from(src.u32())),
            2 => V::Guid(
                src.take(16)
                    .iter()
                    .copied()
                    .chain([0; 16])
                    .take(16)
                    .collect::<Vec<_>>()
                    .try_into()
                    .unwrap(),
            ),
            3 => V::Ctx(Ctx {
                attributes: src.u32(),
                uuid: [src.u8(); 16],
            }),
            4 => V::Ptr(src.u8() & 1 != 0),
            5 => {
                let n = (src.u8() % 32) as usize;
                V::Str((0..n).map(|_| src.u16()).filter(|&c| c != 0).collect())
            }
            _ => {
                let n = (src.u8() % 64) as usize;
                V::Bytes(src.take(n).to_vec())
            }
        };
        match &v {
            V::U32(x) => wr.u32(*x),
            V::U64(x) => wr.u64(*x),
            V::Guid(g) => wr.guid(g),
            V::Ctx(c) => wr.ctx(c),
            V::Ptr(p) => wr.ptr(*p),
            V::Str(s) => wr.wstr(s),
            V::Bytes(b) => wr.conformant_bytes(b),
        }
        vals.push(v);
    }
    let mut r = Reader::new(&wr.buf);
    for v in &vals {
        match v {
            V::U32(x) => assert_eq!(r.u32(), Ok(*x)),
            V::U64(x) => assert_eq!(r.u64(), Ok(*x)),
            V::Guid(g) => assert_eq!(r.guid(), Ok(*g)),
            V::Ctx(c) => assert_eq!(r.ctx(), Ok(*c)),
            V::Ptr(p) => assert_eq!(r.ptr(), Ok(*p)),
            V::Str(s) => assert_eq!(r.wstr().as_ref(), Ok(s)),
            V::Bytes(b) => assert_eq!(r.conformant_bytes(), Ok(&b[..])),
        }
    }
    assert_eq!(r.remaining(), 0, "the writer wrote more than was read back");
}

/// Seeds: an svcctl CreateServiceW stub and an epm-style stub (strings, a unique pointer,
/// a conformant array, a context handle), each with a program that reads it in order.
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
pub fn seeds() -> Vec<Vec<u8>> {
    let w = vmmate_svchost::ndr::w;
    let mut a = Writer::new();
    a.ctx(&Ctx {
        attributes: 0,
        uuid: [7; 16],
    });
    a.wstr(&w("Spooler"));
    a.ptr(true);
    a.wstr(&w("Print Spooler"));
    a.u32(0xf01ff);
    a.u32(0x10);
    a.ptr(false);
    a.conformant_bytes(b"Dep\0\0\0");
    a.u64(0x1122_3344_5566_7788);
    a.guid(&[3; 16]);
    let prog_a = [4u8, 6, 7, 1, 1, 7, 8, 2, 3, 11];
    let mut b = Writer::new();
    b.u32(2);
    b.u32(0);
    b.u32(2);
    b.bytes(&[b'a', 0, 0, 0]);
    b.align(4);
    b.conformant_bytes(&[1, 2, 3, 4, 5]);
    b.u32(0);
    let prog_b = [6u8, 9 | 0x20, 8, 10 | 0x30, 1, 0, 5];
    let mut out = Vec::new();
    for (p, s) in [(&prog_a[..], &a.buf), (&prog_b[..], &b.buf)] {
        let mut v = vec![p.len() as u8];
        v.extend_from_slice(p);
        v.extend_from_slice(s);
        out.push(v);
    }
    out
}
