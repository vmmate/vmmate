#![no_main]
//! vmmate-omaha: the Omaha offline manifest scan over arbitrary package bytes. The
//! first byte picks the read size; every size must give the default scan's answer.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let chunk = 1 + usize::from(data.first().copied().unwrap_or(0)) * 5;
    let got = vmmate_omaha::scan_chunked(data, u64::MAX, chunk);
    assert_eq!(got, vmmate_omaha::scan(data, u64::MAX));
    if let Some(r) = &got {
        let _ = vmmate_omaha::host_for(r);
    }
    let _ = vmmate_omaha::scan_msi(data, data.len() as u64 / 2);
    let _ = vmmate_omaha::parse_tag(data);
    let text = String::from_utf8_lossy(data);
    let args: Vec<&str> = text.split(' ').collect();
    let _ = vmmate_omaha::msi_package(&args);
    let _ = vmmate_omaha::arch_compatible(&text, vmmate_omaha::ARCH_ARM64);
});
