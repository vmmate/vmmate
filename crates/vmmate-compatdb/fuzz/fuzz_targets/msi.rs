//! Hostile MSI (compound file) bytes: the package reader (summary and Property table) and inspect
//! never panic (the controller is panic=abort), a read through a file-like source never passes the
//! read budget, and reading from memory or by position gives the same answer.
#![no_main]
use libfuzzer_sys::fuzz_target;
use vmmate_compatdb::msi::{READ_BUDGET, package, package_of, summary, summary_of};

fn reader<'a>(data: &'a [u8], read: &'a mut u64) -> impl FnMut(u64, &mut [u8]) -> bool + 'a {
    move |off: u64, buf: &mut [u8]| {
        *read += buf.len() as u64;
        let Ok(o) = usize::try_from(off) else {
            return false;
        };
        match o.checked_add(buf.len()).and_then(|e| data.get(o..e)) {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let mut read = 0u64;
    let b = summary(&mut reader(data, &mut read), data.len() as u64);
    assert!(read <= READ_BUDGET, "{read}");
    assert_eq!(summary_of(data), b);
    let mut read = 0u64;
    let p = package(&mut reader(data, &mut read), data.len() as u64);
    assert!(read <= READ_BUDGET, "{read}");
    assert_eq!(package_of(data), p);
    let _ = vmmate_compatdb::inspect(data);
});
