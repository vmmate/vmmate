//! The resource reader the app list and Dock launchers run on every guest program (vmmate-pe
//! `resource`): the leaf walk (`shown_leaves`), the icon and version readers, and the read of a
//! resource section too large to read whole (`compact_resources`, also with small limits so that
//! small inputs take its partial path), then the same readers on its copy. Run with debug
//! assertions (-a).
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_pe::Pe;
use vmmate_pe::resource::{self, ReadLimits};

fn walk(img: &[u8]) {
    let Ok(pe) = Pe::parse(img) else {
        return;
    };
    assert!(resource::shown_leaves(&pe).len() <= resource::MAX_SHOWN_LEAVES);
    let _ = resource::icon_ico(&pe);
    let _ = resource::version_string(&pe, "ProductName");
}

fuzz_target!(|data: &[u8]| {
    walk(data);
    let read = |o: u64, n: u64| {
        let o = usize::try_from(o).ok()?;
        data.get(o..o.checked_add(usize::try_from(n).ok()?)?)
            .map(<[u8]>::to_vec)
    };
    let limits = [
        ReadLimits {
            head: 64 << 10,
            rsrc: 32 << 20,
            tables: 1 << 20,
        },
        ReadLimits {
            head: 4096,
            rsrc: 2048,
            tables: 512,
        },
    ];
    for lim in limits {
        if let Some(c) = resource::compact_resources(data.len() as u64, lim, read) {
            let most =
                lim.head + 512 + lim.tables + lim.rsrc + 8 * resource::MAX_SHOWN_LEAVES as u64;
            assert!(c.len() as u64 <= most, "{} bytes from {lim:?}", c.len());
            walk(&c);
        }
    }
});
