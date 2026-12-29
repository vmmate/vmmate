//! "Will it run?" (vmmate-compatdb): the static inspection of an untrusted installer or program
//! (PE headers, import tables, version resource, marker scan) and the verdict built from it, plus
//! the database parser.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_compatdb::{Db, Query, inspect, verdict};

fuzz_target!(|data: &[u8]| {
    let facts = inspect(data);
    let name = String::from_utf8_lossy(&data[..data.len().min(40)]);
    let _ = verdict(
        Db::bundled(),
        &Query {
            title: Some(&name),
            file_name: Some(&name),
            sha256: None,
            facts: Some(&facts),
        },
    );
    let _ = Db::parse(data);
});
