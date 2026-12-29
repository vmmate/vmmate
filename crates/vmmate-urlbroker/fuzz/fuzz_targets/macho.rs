#![no_main]
//! cdhash's Mach-O parser on any bytes (U3): slices and code directories never panic,
//! and every code directory it returns lies inside the file and starts with its magic.

use libfuzzer_sys::fuzz_target;
use vmmate_urlbroker::cdhash::{CPU_TYPE_ARM64, CPU_TYPE_X86_64, code_directories, slices};

fuzz_target!(|data: &[u8]| {
    for cpu in [CPU_TYPE_ARM64, CPU_TYPE_X86_64] {
        for s in slices(data, cpu) {
            for (_, cd) in code_directories(s) {
                assert!(cd.len() >= 38);
                assert_eq!(&cd[..4], &[0xfa, 0xde, 0x0c, 0x02]);
            }
        }
    }
});
