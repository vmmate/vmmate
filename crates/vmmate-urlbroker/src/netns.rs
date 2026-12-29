//! The names the environment's loopback namespace gives TCP sockets (restated from
//! vmmate-ntmem's `netns.rs`, which is LGPL and is not linked here; `tests::format_matches_netns`
//! pins the restatement against that file's documentation).

/// The namespace's directory inside the environment's wineserver directory.
pub const LO_DIR: &str = "lo";

/// The socket name of TCP port `port` on IPv4 (`t4-<port>`) or IPv6 (`t6-<port>`).
pub fn tcp_name(port: u16, v6: bool) -> String {
    format!("t{}-{port}", if v6 { 6 } else { 4 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(tcp_name(1, false), "t4-1");
        assert_eq!(tcp_name(22885, true), "t6-22885");
    }

    /// The restated format is the one vmmate-ntmem documents (read as text, never linked).
    #[test]
    fn format_matches_netns() {
        let p =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vmmate-ntmem/src/netns.rs");
        let src = std::fs::read_to_string(&p).expect("vmmate-ntmem's netns.rs");
        assert!(
            src.contains("`<server dir>/lo/`"),
            "the namespace directory moved"
        );
        assert!(
            src.contains("`t4-<port>`, `t6-<port>`: TCP on IPv4 / IPv6"),
            "the TCP name format changed"
        );
    }
}
