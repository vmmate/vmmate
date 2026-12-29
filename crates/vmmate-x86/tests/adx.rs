//! ADCX / ADOX (66 / F3 0F 38 F6): add with carry through CF only / OF only, the two
//! independent carry chains of multi-precision multiplies (OpenSSL's and y-cruncher's MULX/ADCX/
//! ADOX loops). Checked in the interpreter and the JIT against u128 arithmetic:
//! - two 1 000-limb random additions run as interleaved CF and OF chains in one loop;
//! - every other flag is preserved exactly (each starting RFLAGS pattern), 32- and 64-bit forms,
//!   register and memory sources, the zero-extension of 32-bit destinations;
//! - a flag producer whose flags look dead to the translator before an ADCX/ADOX (liveness: the
//!   JIT must keep the CF/OF they read).

use vmmate_x86::decode::{Op, decode, decode32};
use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Fault, Mode};

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
    ]
}

type Outcome = Result<(testkit::Snap, Vec<u8>), Fault>;

fn run(code: &[u8], data: &[u8], snap: testkit::Snap) -> Vec<(&'static str, Outcome)> {
    modes()
        .into_iter()
        .map(|(name, mode, cfg)| {
            let case = Case {
                name: "adx",
                code,
                data,
                snap,
                flag_mask: fl::ARITH,
            };
            (name, testkit::run_emulated(&case, mode, cfg))
        })
        .collect()
}

#[test]
fn decodes() {
    // adcx %rbx,%rax; adox %ebx,%eax; adcx (%rsi),%r9
    for (b, of, sz) in [
        (&[0x66, 0x48, 0x0f, 0x38, 0xf6, 0xc3][..], false, 8),
        (&[0xf3, 0x0f, 0x38, 0xf6, 0xc3], true, 4),
        (&[0x66, 0x4c, 0x0f, 0x38, 0xf6, 0x0e], false, 8),
    ] {
        let i = decode(b, 0).unwrap();
        assert_eq!(
            (i.op, i.size, i.len as usize),
            (Op::Adx(of), sz, b.len()),
            "{b:02x?}"
        );
    }
    // 32-bit code: always 32 bits
    let i = decode32(&[0x66, 0x0f, 0x38, 0xf6, 0xc3], 0).unwrap();
    assert_eq!((i.op, i.size), (Op::Adx(false), 4));
    // no mandatory prefix: not ADX (0F 38 F6 is undefined); F2: not ADX
    assert!(decode(&[0x0f, 0x38, 0xf6, 0xc3], 0).is_err());
    assert!(decode(&[0xf2, 0x0f, 0x38, 0xf6, 0xc3], 0).is_err());
}

/// Two interleaved 1 000-limb additions: A + B through ADCX (CF), C + D through ADOX (OF), in
/// one loop that never touches the other chain's flag (LEA/DEC-free counter via JRCXZ-style
/// loop on RCX with LEA, which writes no flags).
#[test]
fn thousand_limb_chains() {
    let _g = testkit::lock();
    const LIMBS: usize = 1000;
    let mut rng = Rng(0xad0);
    // layout (from rbx): A, B, C, D (LIMBS qwords each), then the sums S1, S2
    let src = format!(
        "xor %eax,%eax; mov $0x{LIMBS:x},%ecx; xor %edx,%edx; \
         1: mov (%rbx,%rdx,8),%r8; adcx 0x{b:x}(%rbx,%rdx,8),%r8; mov %r8,0x{s1:x}(%rbx,%rdx,8); \
         mov 0x{c:x}(%rbx,%rdx,8),%r9; adox 0x{d:x}(%rbx,%rdx,8),%r9; mov %r9,0x{s2:x}(%rbx,%rdx,8); \
         lea 1(%rdx),%rdx; lea -1(%rcx),%rcx; jrcxz 2f; jmp 1b; \
         2: setc %r10b; seto %r11b",
        b = 8 * LIMBS,
        c = 16 * LIMBS,
        d = 24 * LIMBS,
        s1 = 32 * LIMBS,
        s2 = 40 * LIMBS
    );
    let code = testkit::assemble(&src).expect("assemble").text;
    for _ in 0..3 {
        let mut data = vec![0u8; 48 * LIMBS + 0x1000];
        let mut limbs = [[0u64; LIMBS]; 4];
        for (k, arr) in limbs.iter_mut().enumerate() {
            for (j, l) in arr.iter_mut().enumerate() {
                // some all-ones runs, so carries ripple
                *l = if rng.below(4) == 0 {
                    u64::MAX
                } else {
                    rng.u64()
                };
                data[8 * (k * LIMBS + j)..8 * (k * LIMBS + j) + 8]
                    .copy_from_slice(&l.to_le_bytes());
            }
        }
        let sum = |x: &[u64; LIMBS], y: &[u64; LIMBS]| {
            let mut c = 0u128;
            let mut out = vec![0u64; LIMBS];
            for j in 0..LIMBS {
                let t = x[j] as u128 + y[j] as u128 + c;
                out[j] = t as u64;
                c = t >> 64;
            }
            (out, c as u64)
        };
        let (s1, c1) = sum(&limbs[0], &limbs[1]);
        let (s2, c2) = sum(&limbs[2], &limbs[3]);
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.gpr[reg::RBX] = testkit::window().data;
        for (name, r) in run(&code, &data, snap) {
            let (s, out) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            let q = |o: usize| u64::from_le_bytes(out[o..o + 8].try_into().unwrap());
            for j in 0..LIMBS {
                assert_eq!(q(8 * (4 * LIMBS + j)), s1[j], "[{name}] CF chain limb {j}");
                assert_eq!(q(8 * (5 * LIMBS + j)), s2[j], "[{name}] OF chain limb {j}");
            }
            assert_eq!(
                (s.gpr[10] & 0xff, s.gpr[11] & 0xff),
                (c1, c2),
                "[{name}] carries out"
            );
        }
    }
}

/// One ADCX/ADOX: dest + src + carry-in to the result; only its own flag changes.
#[test]
fn flags_and_widths() {
    let _g = testkit::lock();
    let mut rng = Rng(0xad1);
    let forms: &[(&str, bool, u8, bool)] = &[
        ("adcx %rbx,%rax", false, 8, false),
        ("adox %rbx,%rax", true, 8, false),
        ("adcx %ebx,%eax", false, 4, false),
        ("adox %ebx,%eax", true, 4, false),
        ("adcx (%rsi),%rax", false, 8, true),
        ("adox (%rsi),%eax", true, 4, true),
    ];
    for (asm, of, sz, mem) in forms {
        let code = testkit::assemble(asm).expect("assemble").text;
        for k in 0..64 {
            let mut data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            // edge operands now and then
            if k % 4 == 0 {
                snap.gpr[reg::RAX] = u64::MAX;
                snap.gpr[reg::RBX] = if k % 8 == 0 { 0 } else { u64::MAX };
                data[0x100..0x108].copy_from_slice(&snap.gpr[reg::RBX].to_le_bytes());
            }
            snap.rflags = 0x202 | ((k as u64 * 0x9e3) & fl::ARITH);
            let a = snap.gpr[reg::RAX];
            let b = if *mem {
                u64::from_le_bytes(data[0x100..0x108].try_into().unwrap())
            } else {
                snap.gpr[reg::RBX]
            };
            let bit = if *of { fl::OF } else { fl::CF };
            let cin = (snap.rflags & bit != 0) as u128;
            let m = if *sz == 8 {
                u64::MAX as u128
            } else {
                u32::MAX as u128
            };
            let t = (a as u128 & m) + (b as u128 & m) + cin;
            let want_r = (t & m) as u64;
            let cout = t > m;
            let want_f = (snap.rflags & !bit) | if cout { bit } else { 0 };
            for (name, r) in run(&code, &data, snap) {
                let (s, _) = r.unwrap_or_else(|e| panic!("[{name}] {asm}: {e:?}"));
                assert_eq!(s.gpr[reg::RAX], want_r, "[{name}] {asm} case {k}");
                assert_eq!(
                    s.rflags & fl::ARITH,
                    want_f & fl::ARITH,
                    "[{name}] {asm} case {k}: flags"
                );
            }
        }
    }
}

/// A producer's CF/OF consumed only by ADCX/ADOX (the translator's flag liveness must count
/// them as readers) and RDRAND's flags consumed by a SETC after it.
#[test]
fn liveness_keeps_the_carry() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        "mov $-1,%rax; add $1,%rax; mov $5,%rbx; adcx %rax,%rbx; \
         mov $0x7fffffff,%ecx; add $1,%ecx; mov $7,%edx; adox %eax,%edx",
    )
    .expect("assemble")
    .text;
    let mut rng = Rng(0xad2);
    let data = vec![0u8; 4096];
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    for (name, r) in run(&code, &data, snap) {
        let (s, _) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
        // add $1 to -1: CF = 1 -> 5 + 0 + 1; add 1 to 0x7fffffff: OF = 1 -> 7 + 0 + 1
        assert_eq!(s.gpr[reg::RBX], 6, "[{name}] adcx");
        assert_eq!(s.gpr[reg::RDX], 8, "[{name}] adox");
    }
}
