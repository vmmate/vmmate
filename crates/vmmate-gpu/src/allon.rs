//! Switches on by default since the all-on build: each is on unless its
//! variable is exactly `0`, its kill switch. docs/release/all-on-switches.md lists every switch the
//! build turned on, with its evidence, and is the bisect map for the test pass.

/// On unless `v` is exactly `0` (unset, `1` and every other value are on).
pub(crate) fn on_value(v: Option<&str>) -> bool {
    v != Some("0")
}

#[cfg(test)]
mod tests {
    use super::on_value;

    /// Each switch the all-on build turned on here, and the source that reads it.
    const READS: &[(&str, &str)] = &[
        ("VMMATE_A8_BORDER", include_str!("a8border.rs")),
        ("VMMATE_D3D12_TILED", include_str!("tiled.rs")),
        ("VMMATE_GPU_RECORDS", include_str!("lib.rs")),
        ("VMMATE_EXEC_SYNC_EVENT", include_str!("lib.rs")),
        ("VMMATE_GPU_SYNC_TIMEOUT", include_str!("lib.rs")),
        ("VMMATE_GPU_CB_KEEP", include_str!("bind.rs")),
        ("VMMATE_GPU_RECORD_STAGE", include_str!("bind.rs")),
        ("VMMATE_GPU_REMOVE_LATCH", include_str!("cbbudget.rs")),
        ("VMMATE_GPU_PROGRESS", include_str!("cbbudget.rs")),
        ("VMMATE_GPU_CB_GROW", include_str!("bind.rs")),
        ("VMMATE_IB_SUMMARY", include_str!("bind.rs")),
        ("VMMATE_GPU_TRUST_INPROC", include_str!("lib.rs")),
        ("VMMATE_GPU_LEAN_VIEWS", include_str!("views.rs")),
        ("VMMATE_D3D12_MTL4", include_str!("d12n/mod.rs")),
        ("VMMATE_D3D12_MTL4_COALESCE", include_str!("d12n/glue.rs")),
    ];

    #[test]
    fn on_unless_exactly_zero() {
        assert!(on_value(None));
        assert!(on_value(Some("1")));
        assert!(on_value(Some("")));
        assert!(!on_value(Some("0")));
        assert!(on_value(Some(" 0")), "only an exact 0 is the kill switch");
    }

    #[test]
    fn every_switch_reads_through_on_value() {
        for (name, src) in READS {
            let quoted = format!("\"{name}\"");
            let lines: Vec<&str> = src.lines().collect();
            let read = lines.iter().enumerate().any(|(i, l)| {
                l.contains(&quoted)
                    && !l.trim_start().starts_with("//")
                    && lines[i.saturating_sub(3)..(i + 2).min(lines.len())]
                        .iter()
                        .any(|p| p.contains("allon::on_value") || p.contains("sync_event_switch("))
            });
            assert!(
                read,
                "{name} is read through crate::allon (default on, 0 off)"
            );
        }
    }

    #[test]
    fn placed_heaps_default_to_mode_1() {
        assert_eq!(crate::placed_heaps_mode(None), 1);
        assert_eq!(crate::placed_heaps_mode(Some("1")), 1);
        assert_eq!(crate::placed_heaps_mode(Some("2")), 2);
        assert_eq!(crate::placed_heaps_mode(Some("0")), 0);
    }
}
