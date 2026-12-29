//! RDTSCP (0F 01 F9): the RDTSC counter in EDX:EAX (upper halves of RAX/RDX cleared) and TSC_AUX
//! in ECX: the executing CPU's number, as Windows programs IA32_TSC_AUX (the same number CPUID
//! leaf 0xB reports as the x2APIC ID here, below the logical CPU count). Monotonic within a
//! thread and against RDTSC, in the interpreter and the JIT; the profile's invariant-TSC bit
//! (0x80000007 EDX 8) and leaf 0x15's ratio describe this counter (review F6).

use vmmate_x86::cpuid::{Profile, Table, counter_hz, topo};
use vmmate_x86::decode::{Op, decode, decode32};
use vmmate_x86::jit::Config;
use vmmate_x86::state::reg;
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Fault, Mode};

type Outcome = Result<(testkit::Snap, Vec<u8>), Fault>;

fn run(code: &[u8], data: &[u8], snap: testkit::Snap) -> Vec<(&'static str, Outcome)> {
    [("interp", Mode::Interp), ("jit", Mode::Jit)]
        .into_iter()
        .map(|(name, mode)| {
            let case = Case {
                name: "rdtscp",
                code,
                data,
                snap,
                flag_mask: 0,
            };
            (name, testkit::run_emulated(&case, mode, Config::default()))
        })
        .collect()
}

#[test]
fn decodes() {
    for i in [
        decode(&[0x0f, 0x01, 0xf9], 0).unwrap(),
        decode32(&[0x0f, 0x01, 0xf9], 0).unwrap(),
    ] {
        assert_eq!((i.op, i.len), (Op::Rdtscp, 3));
    }
}

#[test]
fn counter_and_tsc_aux() {
    let _g = testkit::lock();
    // rdtsc; then 32 rdtscp, each value stored with its TSC_AUX
    let mut src = String::from("rdtsc; shl $32,%rdx; or %rdx,%rax; mov %rax,(%rdi);");
    for k in 1..33 {
        src += &format!(
            "mov $-1,%rcx; rdtscp; mov %rcx,{a}(%rdi); shl $32,%rdx; or %rdx,%rax; mov %rax,{t}(%rdi);",
            a = 0x200 + 8 * k,
            t = 8 * k
        );
    }
    src += "mov $-1,%rax; mov $-1,%rdx; rdtscp";
    let code = testkit::assemble(&src).expect("assemble").text;
    let mut rng = Rng(0x75c);
    let data = vec![0u8; 4096];
    for _ in 0..4 {
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        for (name, r) in run(&code, &data, snap) {
            let (s, out) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            let q =
                |o: usize| u64::from_le_bytes(out[0x400 + o..0x400 + o + 8].try_into().unwrap());
            for k in 1..33 {
                assert!(q(8 * k) >= q(8 * (k - 1)), "[{name}] monotonic at {k}");
                let aux = q(0x200 + 8 * k);
                assert!(aux < topo::logical() as u64, "[{name}] TSC_AUX {aux:#x}");
            }
            assert_eq!(
                (s.gpr[reg::RAX] >> 32, s.gpr[reg::RDX] >> 32),
                (0, 0),
                "[{name}]"
            );
        }
    }
}

/// The profile that reports RDTSCP also says the counter is invariant and gives its rate.
#[test]
fn profile_describes_the_counter() {
    let t = Table::new(Profile::Avx2);
    assert_ne!(t.query(0x8000_0001, 0, 0)[3] & (1 << 27), 0, "RDTSCP");
    assert_ne!(t.query(0x8000_0007, 0, 0)[3] & (1 << 8), 0, "invariant TSC");
    let l15 = t.query(0x15, 0, 0);
    assert_eq!(
        l15[2] as u64 * l15[1] as u64 / l15[0] as u64,
        counter_hz() as u64
    );
    // the counter really runs at that rate (within 5 % over 50 ms)
    let t0 = vmmate_x86::interp::rdtsc();
    let w0 = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let dt = vmmate_x86::interp::rdtsc() - t0;
    let hz = dt as f64 / w0.elapsed().as_secs_f64();
    assert!(
        (hz / counter_hz() as f64 - 1.0).abs() < 0.05,
        "{hz} vs {}",
        counter_hz()
    );
}
