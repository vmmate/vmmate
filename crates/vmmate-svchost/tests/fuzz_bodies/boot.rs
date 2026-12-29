// The boot fuzz body: what the per-boot step parses from bytes it does not control: the
// SMBIOS table (boot::smbios_entries, then the BIOS registry values and processor packages
// built from it), a binary SID (boot::sid_string), the host font list file
// (boot::host_font_list_valid), the update stamp (boot::needs_update) and a guest-writable
// DLL's import names (boot::file_import_names, read from the input as the file). The same
// bytes go to each. Checked: no panic; every structure and string the SMBIOS reader returns
// lies inside the input; a SID string has one component per sub-authority it was given;
// file_import_names reads only inside the file. Returns how many SMBIOS structures, SID
// components, font lists and import names were found.

use vmmate_svchost::boot;

fn inside(outer: &[u8], inner: &[u8]) -> bool {
    let (o, i) = (outer.as_ptr() as usize, inner.as_ptr() as usize);
    i >= o && i + inner.len() <= o + outer.len()
}

pub fn run(data: &[u8]) -> usize {
    let mut found = 0;
    let entries = boot::smbios_entries(data);
    assert!(entries.len() <= 4096);
    for e in &entries {
        assert!(inside(data, e.formatted), "structure outside the table");
        assert!(e.formatted.len() >= 4 && e.formatted[0] == e.ty);
        for id in 0..=255u8 {
            if let Some(s) = e.string(id) {
                assert!(inside(data, s), "string outside the table");
                assert!(!s.contains(&0));
            }
        }
    }
    found += entries.len();
    found += boot::bios_values(&entries).len();
    for p in boot::packages(&entries) {
        assert!(p.threads <= 1024);
        found += 1;
    }
    if let Some(s) = boot::sid_string(data) {
        assert!(s.starts_with("S-"));
        assert_eq!(s.matches('-').count(), 2 + usize::from(data[1]), "{s}");
        found += 1;
    }
    if boot::host_font_list_valid(data) {
        found += 1;
    }
    let _ = boot::needs_update(Some(data), u64::from(data.len() as u32));
    let len = data.len() as u64;
    let mut read_at = |off: u64, buf: &mut [u8]| {
        let Ok(off) = usize::try_from(off) else {
            return false;
        };
        let end = off.checked_add(buf.len());
        assert!(
            end.is_some_and(|e| e <= data.len()),
            "read past the file: {off} + {}",
            buf.len()
        );
        buf.copy_from_slice(&data[off..off + buf.len()]);
        true
    };
    if let Some(names) = boot::file_import_names(len, &mut read_at) {
        found += names.len();
    }
    found
}

/// Seeds: an SMBIOS table like Wine's on a Mac, a user SID, a host font list and a DLL
/// with imports (a test fixture of vmmate-x86).
#[allow(
    dead_code,
    reason = "the seeds are built by tests/fuzz_regress.rs only"
)]
pub fn seeds() -> Vec<Vec<u8>> {
    let mut t = Vec::new();
    let mut put = |ty: u8, mut f: Vec<u8>, strings: &[&str]| {
        f[0] = ty;
        f[1] = f.len() as u8;
        t.extend_from_slice(&f);
        for s in strings {
            t.extend_from_slice(s.as_bytes());
            t.push(0);
        }
        t.push(0);
        if strings.is_empty() {
            t.push(0);
        }
    };
    let mut bios = vec![0u8; 0x18];
    (bios[4], bios[5], bios[8]) = (1, 2, 3);
    put(0, bios, &["Apple Inc.", "1.0", "01/01/2021"]);
    let mut sys = vec![0u8; 0x1b];
    (sys[4], sys[5], sys[6], sys[0x1a]) = (1, 2, 3, 2);
    put(1, sys, &["Apple Inc.", "Mac14,15", "1.0"]);
    let mut bb = vec![0u8; 8];
    (bb[4], bb[5], bb[6]) = (1, 2, 2);
    put(2, bb, &["Apple Inc.", "Mac14,15"]);
    let mut p = vec![0u8; 0x30];
    (p[7], p[0x10], p[0x25], p[0x2e]) = (1, 2, 8, 8);
    put(4, p, &["GenuineIntel", "VirtualApple @ 2.50GHz"]);
    put(127, vec![0u8; 4], &[]);
    let mut smbios = vec![0, 3, 4, 0];
    smbios.extend_from_slice(&(t.len() as u32).to_le_bytes());
    smbios.extend_from_slice(&t);
    let mut sid = vec![1u8, 5, 0, 0, 0, 0, 0, 5];
    for sub in [21u32, 1, 2, 3, 1000] {
        sid.extend_from_slice(&sub.to_le_bytes());
    }
    let fonts = b"/System/Library/Fonts/Helvetica.ttc\0/Library/Fonts/Arial.ttf\0".to_vec();
    let mut out = vec![smbios, sid, fonts];
    let dll = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../vmmate-x86/fixtures/compute.dll"
    );
    if let Ok(d) = std::fs::read(dll) {
        out.push(d);
    }
    out
}
