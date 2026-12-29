//! TIER3 WP-F (880 S1): the `funcseed:` statistics line is reported only once seeding ran, so a
//! UNIT=0 process prints no new line; with UNIT on it names every counter. Its own process: the
//! line depends on process-wide state.

use vmmate_x86::jit::{self, Config, Jit, UNIT_CAP_DEFAULT, funcseed};
use vmmate_x86::testkit;

#[test]
fn stats_line_only_with_unit_on() {
    let _g = testkit::lock();
    let obj = testkit::assemble(".globl _entry\n_entry:\n    call Lf\n    nop\nLf:\n    ret\n")
        .expect("assemble");
    let code = &obj.text[obj.sym("entry")..];
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            0x4000,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    // SAFETY: inside our mapping.
    unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), m as *mut u8, code.len()) };
    let words = |unit_cap| {
        let mut j = Jit::new(Config {
            unit_cap,
            ..Config::default()
        });
        jit::test_translate_words(&mut j, m as u64).expect("translates")
    };
    words(0);
    assert_eq!(funcseed::test_stats_line(), None, "UNIT=0 printed a line");
    words(UNIT_CAP_DEFAULT);
    let line = funcseed::test_stats_line().expect("UNIT on: the line");
    for part in [
        "funcseed: images 0 (failed 0 out of budget 0) functions 0 work 0 insns build 0 ms;",
        "misses planned",
        "windows",
        "inside",
        "refused",
        "unknown",
        "pending",
    ] {
        assert!(line.contains(part), "{part:?} missing in {line:?}");
    }
}
